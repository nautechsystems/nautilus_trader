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

use std::sync::atomic::{AtomicU64, Ordering};

use dashmap::{DashMap, mapref::entry::Entry};
use nautilus_common::{live::sender::EventSender, messages::DataEvent};
use nautilus_model::{data::Data, identifiers::InstrumentId};

use crate::websocket::{
    client::LighterWebSocketClient,
    error::LighterWsError,
    messages::{LighterWsChannel, NautilusWsMessage},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MarketStatsKind {
    MarkPrice,
    IndexPrice,
    FundingRate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MarketStatsFlags {
    pub(super) mark_price: bool,
    pub(super) index_price: bool,
    pub(super) funding_rate: bool,
}

impl MarketStatsFlags {
    pub(super) fn is_empty(self) -> bool {
        !self.mark_price && !self.index_price && !self.funding_rate
    }

    pub(super) fn contains(self, kind: MarketStatsKind) -> bool {
        match kind {
            MarketStatsKind::MarkPrice => self.mark_price,
            MarketStatsKind::IndexPrice => self.index_price,
            MarketStatsKind::FundingRate => self.funding_rate,
        }
    }

    pub(super) fn insert(&mut self, kind: MarketStatsKind) {
        match kind {
            MarketStatsKind::MarkPrice => self.mark_price = true,
            MarketStatsKind::IndexPrice => self.index_price = true,
            MarketStatsKind::FundingRate => self.funding_rate = true,
        }
    }

    pub(super) fn remove(&mut self, kind: MarketStatsKind) {
        match kind {
            MarketStatsKind::MarkPrice => self.mark_price = false,
            MarketStatsKind::IndexPrice => self.index_price = false,
            MarketStatsKind::FundingRate => self.funding_rate = false,
        }
    }
}

impl From<MarketStatsKind> for MarketStatsFlags {
    fn from(kind: MarketStatsKind) -> Self {
        let mut flags = Self::default();
        flags.insert(kind);
        flags
    }
}

#[derive(Clone, Debug)]
pub(super) struct MarketStatsSubscription {
    pub(super) channel: LighterWsChannel,
    pub(super) flags: MarketStatsFlags,
}

impl MarketStatsSubscription {
    pub(super) fn new(channel: LighterWsChannel, kind: MarketStatsKind) -> Self {
        Self {
            channel,
            flags: kind.into(),
        }
    }
}

#[derive(Debug)]
pub(super) struct MarketStatsSubscriptions {
    subscriptions: DashMap<InstrumentId, MarketStatsSubscription>,
    generations: DashMap<InstrumentId, u64>,
    next_generation: AtomicU64,
}

impl MarketStatsSubscriptions {
    pub(super) fn new() -> Self {
        Self {
            subscriptions: DashMap::new(),
            generations: DashMap::new(),
            next_generation: AtomicU64::new(1),
        }
    }

    pub(super) fn activate(
        &self,
        instrument_id: InstrumentId,
        channel: LighterWsChannel,
        kind: MarketStatsKind,
    ) -> Option<(LighterWsChannel, u64)> {
        let generation_entry = self
            .generations
            .entry(instrument_id)
            .or_insert_with(|| self.next_generation.fetch_add(1, Ordering::Relaxed));
        let generation = *generation_entry;

        let subscribe_channel = match self.subscriptions.entry(instrument_id) {
            Entry::Occupied(mut entry) => {
                let subscription = entry.get_mut();
                let should_subscribe = subscription.flags.is_empty();
                subscription.flags.insert(kind);
                should_subscribe.then(|| subscription.channel.clone())
            }
            Entry::Vacant(entry) => {
                entry.insert(MarketStatsSubscription::new(channel.clone(), kind));
                Some(channel)
            }
        };

        drop(generation_entry);

        subscribe_channel.map(|channel| (channel, generation))
    }

    pub(super) fn deactivate(
        &self,
        instrument_id: InstrumentId,
        kind: MarketStatsKind,
    ) -> Option<LighterWsChannel> {
        // Hold the shard lock across removal so a concurrent activate cannot re-add an erased flag
        let generation = self.generations.entry(instrument_id);

        match self.subscriptions.entry(instrument_id) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().flags.remove(kind);

                if entry.get().flags.is_empty() {
                    if let Entry::Occupied(generation) = generation {
                        generation.remove();
                    }

                    Some(entry.remove().channel)
                } else {
                    None
                }
            }
            Entry::Vacant(_) => None,
        }
    }

    pub(super) fn rollback(&self, instrument_id: InstrumentId, failed_generation: u64) {
        let Entry::Occupied(generation) = self.generations.entry(instrument_id) else {
            return;
        };

        if *generation.get() != failed_generation {
            return;
        }

        self.subscriptions.remove(&instrument_id);
        generation.remove();
    }

    pub(super) fn clear(&self) {
        self.subscriptions.clear();
        self.generations.clear();
    }

    pub(super) fn emit_ws_message(
        &self,
        sender: &EventSender<DataEvent>,
        message: &NautilusWsMessage,
    ) -> bool {
        let (instrument_id, kind, data, label) = match message {
            NautilusWsMessage::MarkPrice(mark_price) => (
                mark_price.instrument_id,
                MarketStatsKind::MarkPrice,
                Data::MarkPrice(*mark_price),
                "mark price",
            ),
            NautilusWsMessage::IndexPrice(index_price) => (
                index_price.instrument_id,
                MarketStatsKind::IndexPrice,
                Data::IndexPrice(*index_price),
                "index price",
            ),
            NautilusWsMessage::FundingRate(funding_rate) => (
                funding_rate.instrument_id,
                MarketStatsKind::FundingRate,
                Data::FundingRate(*funding_rate),
                "funding rate",
            ),
            _ => return false,
        };

        if !self.is_subscribed(&instrument_id, kind) {
            return false;
        }

        if let Err(e) = sender.send(DataEvent::Data(data)) {
            log::error!("Failed to send {label}: {e}");
        }

        true
    }

    fn is_subscribed(&self, instrument_id: &InstrumentId, kind: MarketStatsKind) -> bool {
        self.subscriptions
            .get(instrument_id)
            .is_some_and(|subscription| subscription.flags.contains(kind))
    }
}

pub(super) async fn subscribe_channel(
    ws_client: LighterWebSocketClient,
    channel: LighterWsChannel,
) -> Result<(), LighterWsError> {
    match channel {
        LighterWsChannel::MarketStats(selection) => {
            ws_client.subscribe_market_stats(selection).await
        }
        LighterWsChannel::SpotMarketStats(selection) => {
            ws_client.subscribe_spot_market_stats(selection).await
        }
        _ => unreachable!("market-stats subscription called with non-market-stats channel"),
    }
}

pub(super) async fn unsubscribe_channel(
    ws_client: LighterWebSocketClient,
    channel: LighterWsChannel,
) -> Result<(), LighterWsError> {
    match channel {
        LighterWsChannel::MarketStats(selection) => {
            ws_client.unsubscribe_market_stats(selection).await
        }
        LighterWsChannel::SpotMarketStats(selection) => {
            ws_client.unsubscribe_spot_market_stats(selection).await
        }
        _ => unreachable!("market-stats unsubscription called with non-market-stats channel"),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::{FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate},
        identifiers::Symbol,
        types::Price,
    };
    use rstest::rstest;
    use rust_decimal::Decimal;

    use super::*;
    use crate::{common::consts::LIGHTER_VENUE, websocket::messages::LighterMarketSelection};

    #[rstest]
    fn test_market_stats_ws_forwarding_filters_by_instrument_and_kind() {
        let market_stats = MarketStatsSubscriptions::new();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let event_sender: EventSender<DataEvent> = sender.into();
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), *LIGHTER_VENUE);
        let other_instrument_id = InstrumentId::new(Symbol::new("BTC-PERP"), *LIGHTER_VENUE);
        let channel = LighterWsChannel::MarketStats(LighterMarketSelection::Market(0));

        let mark_msg = NautilusWsMessage::MarkPrice(MarkPriceUpdate::new(
            instrument_id,
            Price::from("2000.00"),
            UnixNanos::from(10),
            UnixNanos::from(1),
        ));
        let index_msg = NautilusWsMessage::IndexPrice(IndexPriceUpdate::new(
            instrument_id,
            Price::from("1999.50"),
            UnixNanos::from(11),
            UnixNanos::from(1),
        ));
        let funding_msg = NautilusWsMessage::FundingRate(FundingRateUpdate::new(
            instrument_id,
            Decimal::new(12, 6),
            None,
            Some(UnixNanos::from(100)),
            UnixNanos::from(12),
            UnixNanos::from(1),
        ));

        // Subscribe only to MarkPrice: IndexPrice and FundingRate on the same instrument must drop.
        market_stats.activate(instrument_id, channel.clone(), MarketStatsKind::MarkPrice);
        assert!(market_stats.emit_ws_message(&event_sender, &mark_msg));
        assert!(!market_stats.emit_ws_message(&event_sender, &index_msg));
        assert!(!market_stats.emit_ws_message(&event_sender, &funding_msg));

        match receiver.try_recv().unwrap() {
            DataEvent::Data(Data::MarkPrice(update)) => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.value, Price::from("2000.00"));
            }
            event => panic!("expected mark price update, was {event:?}"),
        }

        assert!(receiver.try_recv().is_err());

        // Activate IndexPrice and FundingRate too: all three forward, other instrument still drops.
        market_stats.activate(instrument_id, channel.clone(), MarketStatsKind::IndexPrice);
        market_stats.activate(instrument_id, channel, MarketStatsKind::FundingRate);
        assert!(market_stats.emit_ws_message(&event_sender, &index_msg));
        assert!(market_stats.emit_ws_message(&event_sender, &funding_msg));

        match receiver.try_recv().unwrap() {
            DataEvent::Data(Data::IndexPrice(update)) => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.value, Price::from("1999.50"));
            }
            event => panic!("expected index price update, was {event:?}"),
        }

        match receiver.try_recv().unwrap() {
            DataEvent::Data(Data::FundingRate(update)) => {
                assert_eq!(update.instrument_id, instrument_id);
                assert_eq!(update.rate, Decimal::new(12, 6));
            }
            event => panic!("expected funding rate update, was {event:?}"),
        }

        assert!(!market_stats.emit_ws_message(
            &event_sender,
            &NautilusWsMessage::MarkPrice(MarkPriceUpdate::new(
                other_instrument_id,
                Price::from("1.00"),
                UnixNanos::from(13),
                UnixNanos::from(1),
            )),
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[rstest]
    fn test_market_stats_clear_resets_forwarding_and_requires_fresh_subscribe() {
        let market_stats = MarketStatsSubscriptions::new();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let event_sender: EventSender<DataEvent> = sender.into();
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), *LIGHTER_VENUE);
        let channel = LighterWsChannel::MarketStats(LighterMarketSelection::Market(0));

        let (_, first_generation) = market_stats
            .activate(instrument_id, channel.clone(), MarketStatsKind::MarkPrice)
            .expect("initial subscribe");

        market_stats.clear();

        assert!(!market_stats.subscriptions.contains_key(&instrument_id));
        assert!(!market_stats.generations.contains_key(&instrument_id));
        assert!(!market_stats.emit_ws_message(
            &event_sender,
            &NautilusWsMessage::MarkPrice(MarkPriceUpdate::new(
                instrument_id,
                Price::from("2000.00"),
                UnixNanos::from(10),
                UnixNanos::from(1),
            )),
        ));
        assert!(receiver.try_recv().is_err());

        let (_, second_generation) = market_stats
            .activate(instrument_id, channel, MarketStatsKind::MarkPrice)
            .expect("reactivate after clear must request channel subscribe");
        assert!(second_generation > first_generation);
    }

    #[rstest]
    fn test_rollback_market_stats_subscription_clears_piggybacked_flags() {
        let market_stats = MarketStatsSubscriptions::new();
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), *LIGHTER_VENUE);
        let channel = LighterWsChannel::MarketStats(LighterMarketSelection::Market(0));
        let (_, generation) = market_stats
            .activate(instrument_id, channel.clone(), MarketStatsKind::MarkPrice)
            .expect("initial channel subscribe");
        assert!(
            market_stats
                .activate(instrument_id, channel, MarketStatsKind::IndexPrice)
                .is_none()
        );

        market_stats.rollback(instrument_id, generation);

        assert!(
            !market_stats.subscriptions.contains_key(&instrument_id),
            "all flags share the failed underlying channel",
        );
        assert!(!market_stats.generations.contains_key(&instrument_id));
    }

    #[rstest]
    fn test_rollback_market_stats_subscription_keeps_replacement_generation() {
        let market_stats = MarketStatsSubscriptions::new();
        let instrument_id = InstrumentId::new(Symbol::new("ETH-PERP"), *LIGHTER_VENUE);
        let channel = LighterWsChannel::MarketStats(LighterMarketSelection::Market(0));

        let (_, stale_generation) = market_stats
            .activate(instrument_id, channel.clone(), MarketStatsKind::MarkPrice)
            .expect("initial subscribe");
        market_stats.deactivate(instrument_id, MarketStatsKind::MarkPrice);
        let (_, replacement_generation) = market_stats
            .activate(instrument_id, channel, MarketStatsKind::FundingRate)
            .expect("replacement subscribe");

        market_stats.rollback(instrument_id, stale_generation);

        assert_eq!(
            market_stats
                .subscriptions
                .get(&instrument_id)
                .expect("replacement retained")
                .flags,
            MarketStatsFlags {
                funding_rate: true,
                ..Default::default()
            },
        );
        assert_eq!(
            market_stats
                .generations
                .get(&instrument_id)
                .map(|value| *value),
            Some(replacement_generation),
        );
    }
}
