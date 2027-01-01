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

//! Per-series option chain aggregator for event accumulation and snapshots.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet},
};

use nautilus_core::{DurationNanos, UnixNanos, correctness::CorrectnessResult};
use nautilus_model::{
    data::{
        QuoteTick, TradeTick,
        option_chain::{OptionChainSlice, OptionGreeks, OptionStrikeData, StrikeRange},
    },
    enums::OptionKind,
    identifiers::{InstrumentId, OptionSeriesId},
    types::Price,
};
use rust_decimal::prelude::ToPrimitive;

use super::{
    AtmTracker,
    constants::{DEFAULT_REBALANCE_COOLDOWN, DEFAULT_REBALANCE_HYSTERESIS},
};

/// Accumulates quotes, trades, and Greeks and builds snapshots for an option series.
///
/// The active set is a subset of the series catalog, which includes contracts
/// added through [`Self::add_instrument`]. For delta ranges, the active set
/// tracks discovery subscriptions, and snapshots apply the delta filter.
/// Greeks can contribute to the highest accepted source event time before the
/// first quote or trade arrives. Rebalancing can evict strike data while that time persists.
#[derive(Debug)]
pub struct OptionChainAggregator {
    series_id: OptionSeriesId,
    strike_range: StrikeRange,
    atm_tracker: AtmTracker,
    instruments: HashMap<InstrumentId, (Price, OptionKind)>,
    active_ids: HashSet<InstrumentId>,
    last_atm_strike: Option<Price>,
    hysteresis: f64,
    cooldown_ns: DurationNanos,
    last_rebalance_ns: Option<UnixNanos>,
    max_ts_event: UnixNanos,
    pending_greeks: HashMap<InstrumentId, OptionGreeks>,
    call_buffer: BTreeMap<Price, StrikeObservations>,
    put_buffer: BTreeMap<Price, StrikeObservations>,
}

impl OptionChainAggregator {
    /// Creates a new aggregator for the given series.
    ///
    /// `instruments` contains ALL instruments for the series. The initial
    /// `active_ids` subset is resolved from the strike range and the current
    /// ATM price. ATM-based ranges defer subscriptions until the price is known.
    pub fn new(
        series_id: OptionSeriesId,
        strike_range: StrikeRange,
        atm_tracker: AtmTracker,
        instruments: HashMap<InstrumentId, (Price, OptionKind)>,
    ) -> Self {
        let mut aggregator = Self {
            series_id,
            strike_range,
            atm_tracker,
            instruments,
            active_ids: HashSet::new(),
            last_atm_strike: None,
            hysteresis: DEFAULT_REBALANCE_HYSTERESIS,
            cooldown_ns: DEFAULT_REBALANCE_COOLDOWN,
            last_rebalance_ns: None,
            max_ts_event: UnixNanos::default(),
            pending_greeks: HashMap::new(),
            call_buffer: BTreeMap::new(),
            put_buffer: BTreeMap::new(),
        };

        aggregator.recompute_active_set();
        aggregator
    }

    /// Returns a mutable reference to the ATM tracker.
    pub fn atm_tracker_mut(&mut self) -> &mut AtmTracker {
        &mut self.atm_tracker
    }

    pub(crate) fn try_update_atm_from_greeks(
        &mut self,
        greeks: &OptionGreeks,
    ) -> CorrectnessResult<()> {
        if self.atm_tracker.try_update_from_option_greeks(greeks)? {
            self.max_ts_event = self.max_ts_event.max(greeks.ts_event);
        }

        Ok(())
    }

    pub(super) fn update_reference(&mut self, price: Price, ts_event: UnixNanos) -> bool {
        let changed = self.atm_tracker.atm_price() != Some(price);
        self.atm_tracker.set_initial_price(price);
        self.max_ts_event = self.max_ts_event.max(ts_event);
        changed
    }

    /// Returns the currently active instrument IDs.
    #[must_use]
    pub fn instrument_ids(&self) -> Vec<InstrumentId> {
        self.active_ids.iter().copied().collect()
    }

    /// Returns a reference to the active instrument ID set.
    #[must_use]
    pub fn active_ids(&self) -> &HashSet<InstrumentId> {
        &self.active_ids
    }

    /// Returns the series ID.
    #[must_use]
    pub fn series_id(&self) -> OptionSeriesId {
        self.series_id
    }

    /// Returns `true` if the given timestamp is at or past the series expiration.
    #[must_use]
    pub fn is_expired(&self, now_ns: UnixNanos) -> bool {
        now_ns >= self.series_id.expiration_ns
    }

    /// Returns a reference to the full instrument set.
    #[must_use]
    pub fn instruments(&self) -> &HashMap<InstrumentId, (Price, OptionKind)> {
        &self.instruments
    }

    /// Returns all instrument IDs in the full set.
    #[must_use]
    pub fn all_instrument_ids(&self) -> Vec<InstrumentId> {
        self.instruments.keys().copied().collect()
    }

    /// Returns `true` if the instrument catalog is empty.
    #[must_use]
    pub fn is_catalog_empty(&self) -> bool {
        self.instruments.is_empty()
    }

    /// Permanently removes an instrument from the catalog.
    ///
    /// Clears pending Greeks and, for a delta range, discards the active
    /// contract's observations. Price-based ranges can fall back to a sibling
    /// contract's observations or retain a quote-only entry for the strike.
    /// Returns `true` if the instrument was found and removed.
    #[must_use]
    pub fn remove_instrument(&mut self, instrument_id: &InstrumentId) -> bool {
        let Some((strike, kind)) = self.instruments.remove(instrument_id) else {
            return false;
        };

        let was_active = self.active_ids.remove(instrument_id);
        self.pending_greeks.remove(instrument_id);

        let remove_buffer = if self.is_delta() {
            was_active
        } else {
            !self
                .instruments
                .values()
                .any(|(s, k)| *s == strike && *k == kind)
        };

        let buffer = match kind {
            OptionKind::Call => &mut self.call_buffer,
            OptionKind::Put => &mut self.put_buffer,
        };

        if remove_buffer
            || buffer
                .get_mut(&strike)
                .is_some_and(|data| !data.remove(*instrument_id))
        {
            buffer.remove(&strike);
        }

        true
    }

    /// Returns a reference to the ATM tracker.
    #[must_use]
    pub fn atm_tracker(&self) -> &AtmTracker {
        &self.atm_tracker
    }

    /// Recomputes the active instrument set from the current ATM price.
    ///
    /// Returns the new active instrument IDs. Used during bootstrap when the
    /// first ATM price arrives after deferred subscription setup.
    pub fn recompute_active_set(&mut self) -> Vec<InstrumentId> {
        let atm_price = self.atm_tracker.atm_price();
        let all_strikes = Self::sorted_strikes(&self.instruments);
        self.active_ids = self.resolve_active_ids(atm_price, &all_strikes);
        self.last_atm_strike =
            atm_price.and_then(|atm| Self::find_closest_strike(&all_strikes, atm));
        self.active_ids.iter().copied().collect()
    }

    pub(super) const fn is_delta(&self) -> bool {
        matches!(self.strike_range, StrikeRange::Delta { .. })
    }

    fn resolve_active_ids(
        &self,
        atm_price: Option<Price>,
        all_strikes: &[Price],
    ) -> HashSet<InstrumentId> {
        const DELTA_DISCOVERY_RANGE: StrikeRange = StrikeRange::AtmRelative {
            strikes_above: 10,
            strikes_below: 10,
        };

        let is_delta = self.is_delta();
        let range = if is_delta {
            &DELTA_DISCOVERY_RANGE
        } else {
            &self.strike_range
        };

        let strikes: HashSet<_> = range.resolve(atm_price, all_strikes).into_iter().collect();
        let instruments = self
            .instruments
            .iter()
            .filter(|(_, (strike, _))| strikes.contains(strike));

        if is_delta {
            // Keep one stable ID per leg so aliases cannot increase discovery fanout
            let mut legs = HashMap::new();
            for (&id, &leg) in instruments {
                let selected = legs.entry(leg).or_insert(id);
                *selected = id.min(*selected);
            }

            legs.into_values().collect()
        } else {
            instruments.map(|(&id, _)| id).collect()
        }
    }

    fn resolve_delta(&self, target: f64, tolerance: f64, all_strikes: &[Price]) -> HashSet<Price> {
        let fallback: HashSet<_> = self
            .strike_range
            .resolve(self.last_atm_strike, all_strikes)
            .into_iter()
            .collect();
        let mut selected = HashSet::new();

        for id in &self.active_ids {
            let (strike, kind) = self.instruments[id];
            match self.instrument_greeks(id, strike, kind) {
                Some(greeks) if Self::delta_within_band(greeks.delta, target, tolerance) => {
                    selected.insert(strike);
                }
                None if fallback.contains(&strike) => return fallback,
                _ => {}
            }
        }

        if selected.is_empty() {
            fallback
        } else {
            selected
        }
    }

    fn instrument_greeks(
        &self,
        id: &InstrumentId,
        strike: Price,
        kind: OptionKind,
    ) -> Option<&OptionGreeks> {
        let buffer = match kind {
            OptionKind::Call => &self.call_buffer,
            OptionKind::Put => &self.put_buffer,
        };

        buffer
            .get(&strike)
            .filter(|data| data.instrument_id == *id)
            .and_then(|data| data.latest.greeks.as_ref())
            .or_else(|| self.pending_greeks.get(id))
    }

    fn delta_within_band(delta: f64, target: f64, tolerance: f64) -> bool {
        (delta.abs() - target).abs() <= tolerance
    }

    /// Adds a newly discovered instrument to the series.
    ///
    /// Returns `true` if the instrument was newly inserted. Returns `false`
    /// if it was already known. Price-based ranges immediately activate
    /// instruments in range. Delta ranges refresh their bounded discovery set
    /// through the manager.
    #[must_use]
    pub fn add_instrument(
        &mut self,
        instrument_id: InstrumentId,
        strike: Price,
        kind: OptionKind,
    ) -> bool {
        if self.instruments.contains_key(&instrument_id) {
            return false;
        }

        let buffer = match kind {
            OptionKind::Call => &mut self.call_buffer,
            OptionKind::Put => &mut self.put_buffer,
        };

        if buffer
            .get(&strike)
            .is_some_and(|data| data.instrument_id == instrument_id)
        {
            buffer.remove(&strike);
        }

        self.instruments.insert(instrument_id, (strike, kind));

        if !self.is_delta() {
            let all_strikes = Self::sorted_strikes(&self.instruments);
            let atm_price = self.atm_tracker.atm_price();

            if self
                .strike_range
                .resolve(atm_price, &all_strikes)
                .contains(&strike)
            {
                self.active_ids.insert(instrument_id);
            }
        }

        true
    }

    /// Returns sorted, deduplicated strikes from the given instruments.
    fn sorted_strikes(instruments: &HashMap<InstrumentId, (Price, OptionKind)>) -> Vec<Price> {
        let mut strikes: Vec<Price> = instruments.values().map(|(s, _)| *s).collect();
        strikes.sort();
        strikes.dedup();
        strikes
    }

    /// Finds the strike in `all_strikes` closest to `atm`.
    fn find_closest_strike(all_strikes: &[Price], atm: Price) -> Option<Price> {
        all_strikes
            .iter()
            .min_by_key(|strike| strike.raw().abs_diff(atm.raw()))
            .copied()
    }

    /// Handles an incoming quote tick by updating the accumulator buffers.
    pub fn update_quote(&mut self, quote: &QuoteTick) {
        if self.is_expired(quote.ts_event) {
            log::warn!(
                "Dropping quote for {}, series {} expired at {}",
                quote.instrument_id,
                self.series_id,
                self.series_id.expiration_ns,
            );
            return;
        }

        if self.update_strike(quote.instrument_id, |data| {
            data.quote = Some(*quote);
            true
        }) {
            self.max_ts_event = self.max_ts_event.max(quote.ts_event);
        }
    }

    pub(super) fn update_trade(&mut self, trade: &TradeTick) -> bool {
        if self.is_expired(trade.ts_event.max(trade.ts_init)) {
            return false;
        }

        let accepted = self.update_strike(trade.instrument_id, |data| {
            if data
                .trade
                .is_some_and(|last| (trade.ts_event, trade.ts_init) < (last.ts_event, last.ts_init))
            {
                return false;
            }

            data.trade = Some(*trade);
            true
        });

        if accepted {
            self.max_ts_event = self.max_ts_event.max(trade.ts_event);
        }

        accepted
    }

    fn update_strike(
        &mut self,
        instrument_id: InstrumentId,
        update: impl FnOnce(&mut OptionStrikeData) -> bool,
    ) -> bool {
        if !self.active_ids.contains(&instrument_id) {
            return false;
        }

        let (strike, kind) = self.instruments[&instrument_id];
        let buffer = match kind {
            OptionKind::Call => &mut self.call_buffer,
            OptionKind::Put => &mut self.put_buffer,
        };

        let mut initialize = || OptionStrikeData {
            quote: None,
            trade: None,
            greeks: self.pending_greeks.remove(&instrument_id),
        };

        let observations = buffer.entry(strike).or_insert_with(|| StrikeObservations {
            instrument_id,
            latest: initialize(),
            aliases: Vec::new(),
        });

        if instrument_id == observations.instrument_id {
            return update(&mut observations.latest);
        }

        let accepted = if let Some(data) = observations.get_mut(instrument_id) {
            update(data)
        } else {
            let mut data = initialize();
            let accepted = update(&mut data);
            observations.aliases.push((instrument_id, data));
            accepted
        };

        if accepted {
            observations.select(
                instrument_id,
                self.active_ids.contains(&observations.instrument_id),
            );
        }

        accepted
    }

    /// Handles incoming greeks by updating the accumulator buffers.
    /// Greeks received before the first quote or trade are buffered until it arrives.
    pub fn update_greeks(&mut self, greeks: &OptionGreeks) {
        if self.is_expired(greeks.ts_event) {
            log::warn!(
                "Dropping greeks for {}, series {} expired at {}",
                greeks.instrument_id,
                self.series_id,
                self.series_id.expiration_ns,
            );
            return;
        }

        if !self.active_ids.contains(&greeks.instrument_id) {
            return;
        }

        if let Some(&(strike, kind)) = self.instruments.get(&greeks.instrument_id) {
            self.max_ts_event = self.max_ts_event.max(greeks.ts_event);

            let buffer = match kind {
                OptionKind::Call => &mut self.call_buffer,
                OptionKind::Put => &mut self.put_buffer,
            };

            if let Some(data) = buffer
                .get_mut(&strike)
                .and_then(|data| data.get_mut(greeks.instrument_id))
            {
                data.greeks = Some(*greeks);
            } else {
                self.pending_greeks.insert(greeks.instrument_id, *greeks);
            }
        }
    }

    /// Creates a point-in-time snapshot from accumulated buffers, applying strike filtering.
    ///
    /// Buffers retain the latest observations across snapshots.
    pub fn snapshot(&self, ts_init: UnixNanos) -> OptionChainSlice {
        let atm_price = self.atm_tracker.atm_price();

        // Use catalog strikes for ATM strike (most accurate closest-strike lookup)
        let catalog_strikes = Self::sorted_strikes(&self.instruments);
        let atm_strike = atm_price.and_then(|atm| Self::find_closest_strike(&catalog_strikes, atm));

        let active_strikes: HashSet<Price> = match self.strike_range {
            StrikeRange::Delta { target, tolerance } if self.last_atm_strike.is_some() => {
                self.resolve_delta(target, tolerance, &catalog_strikes)
            }
            _ => self
                .active_ids
                .iter()
                .map(|id| self.instruments[id].0)
                .collect(),
        };

        let collect_buffer = |buffer: &BTreeMap<Price, StrikeObservations>| {
            let mut filtered = BTreeMap::new();

            for (strike, data) in buffer {
                if active_strikes.contains(strike) {
                    filtered.insert(*strike, data.latest.clone());
                }
            }

            filtered
        };

        let calls = collect_buffer(&self.call_buffer);
        let puts = collect_buffer(&self.put_buffer);

        OptionChainSlice {
            series_id: self.series_id,
            atm_strike,
            calls,
            puts,
            ts_event: self.max_ts_event,
            ts_init,
        }
    }

    /// Returns `true` if both buffers are empty.
    #[must_use]
    pub fn is_buffer_empty(&self) -> bool {
        self.call_buffer.is_empty() && self.put_buffer.is_empty()
    }

    /// Checks whether the instrument set should be rebalanced around the current ATM.
    ///
    /// Returns `None` when no rebalancing is needed (fixed ranges, no ATM price,
    /// ATM strike unchanged, hysteresis not exceeded, or cooldown not elapsed).
    /// Returns `Some(RebalanceAction)` with instrument add/remove lists when the
    /// closest ATM strike shifts past the hysteresis threshold.
    ///
    /// Delta ranges rebalance their discovery subscriptions when the nearest
    /// strike changes and the cooldown expires. Snapshot selection uses the
    /// latest Greeks independently of the subscription cooldown.
    #[must_use]
    pub fn check_rebalance(&self, now_ns: UnixNanos) -> Option<RebalanceAction> {
        // Fixed ranges never rebalance
        if matches!(self.strike_range, StrikeRange::Fixed(_)) {
            return None;
        }

        let atm_price = self.atm_tracker.atm_price()?;
        let all_strikes = Self::sorted_strikes(&self.instruments);
        let current_atm_strike = Self::find_closest_strike(&all_strikes, atm_price)?;
        if self.last_atm_strike == Some(current_atm_strike) {
            return None;
        }

        if !self.is_delta() && self.within_hysteresis_band(atm_price, &all_strikes) {
            return None;
        }

        // Cooldown check
        if !self.cooldown_ns.is_zero()
            && let Some(last_ts) = self.last_rebalance_ns
            && now_ns.saturating_duration_since(last_ts) < self.cooldown_ns
        {
            return None;
        }

        Some(self.rebalance_to(atm_price, &all_strikes))
    }

    fn within_hysteresis_band(&self, atm_price: Price, all_strikes: &[Price]) -> bool {
        let Some(last_strike) = self.last_atm_strike else {
            return false;
        };

        if self.hysteresis <= 0.0 {
            return false;
        }

        let next_strike = match atm_price.cmp(&last_strike) {
            Ordering::Greater => all_strikes.iter().find(|s| **s > last_strike),
            Ordering::Less => all_strikes.iter().rev().find(|s| **s < last_strike),
            Ordering::Equal => return false,
        };

        let Some(next) = next_strike else {
            return false;
        };

        let progress = (atm_price.as_decimal() - last_strike.as_decimal()).abs();
        let gap = (next.as_decimal() - last_strike.as_decimal()).abs();
        let progress_ratio = (progress / gap).to_f64().unwrap_or(f64::MAX);
        progress_ratio < self.hysteresis
    }

    pub(super) fn check_delta_catalog_rebalance(&self) -> Option<RebalanceAction> {
        if !self.is_delta() {
            return None;
        }

        let atm = self.atm_tracker.atm_price()?;
        let strikes = Self::sorted_strikes(&self.instruments);
        let action = self.rebalance_to(atm, &strikes);
        (!action.add.is_empty() || !action.remove.is_empty()).then_some(action)
    }

    pub(super) fn check_reference_rebalance(&self) -> Option<RebalanceAction> {
        if matches!(self.strike_range, StrikeRange::Fixed(_)) {
            return None;
        }

        let atm = self.atm_tracker.atm_price()?;
        let strikes = Self::sorted_strikes(&self.instruments);
        let action = self.rebalance_to(atm, &strikes);
        let atm_moved =
            self.is_delta() && Self::find_closest_strike(&strikes, atm) != self.last_atm_strike;
        (atm_moved || !action.add.is_empty() || !action.remove.is_empty()).then_some(action)
    }

    fn rebalance_to(&self, atm: Price, strikes: &[Price]) -> RebalanceAction {
        let new_active = self.resolve_active_ids(Some(atm), strikes);
        let add = new_active.difference(&self.active_ids).copied().collect();
        let remove = self.active_ids.difference(&new_active).copied().collect();
        RebalanceAction { add, remove }
    }

    /// Applies a rebalance action: updates the active ID set, cleans stale buffers,
    /// and records the rebalance timestamp.
    pub fn apply_rebalance(&mut self, action: &RebalanceAction, now_ns: UnixNanos) {
        for id in &action.add {
            self.active_ids.insert(*id);
        }

        for id in &action.remove {
            self.active_ids.remove(id);
        }

        if self.is_delta() {
            let is_active =
                |data: &StrikeObservations| self.active_ids.contains(&data.instrument_id);

            self.call_buffer.retain(|_, data| is_active(data));
            self.put_buffer.retain(|_, data| is_active(data));
        } else {
            let active_strikes: HashSet<Price> = self
                .active_ids
                .iter()
                .map(|id| self.instruments[id].0)
                .collect();
            self.call_buffer
                .retain(|strike, _| active_strikes.contains(strike));
            self.put_buffer
                .retain(|strike, _| active_strikes.contains(strike));
        }

        self.pending_greeks
            .retain(|id, _| self.active_ids.contains(id));

        // Update last_atm_strike and record rebalance timestamp
        if let Some(atm) = self.atm_tracker.atm_price() {
            let all_strikes = Self::sorted_strikes(&self.instruments);
            self.last_atm_strike = Self::find_closest_strike(&all_strikes, atm);
        }
        self.last_rebalance_ns = Some(now_ns);
    }
}

/// Describes instruments to add and remove during an ATM rebalance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebalanceAction {
    /// Instruments to subscribe to (newly in range).
    pub add: Vec<InstrumentId>,
    /// Instruments to unsubscribe from (no longer in range).
    pub remove: Vec<InstrumentId>,
}

#[derive(Debug)]
struct StrikeObservations {
    instrument_id: InstrumentId,
    latest: OptionStrikeData,
    aliases: Vec<(InstrumentId, OptionStrikeData)>,
}

impl StrikeObservations {
    fn get_mut(&mut self, id: InstrumentId) -> Option<&mut OptionStrikeData> {
        if self.instrument_id == id {
            Some(&mut self.latest)
        } else {
            self.aliases
                .iter_mut()
                .find(|(alias, _)| *alias == id)
                .map(|(_, data)| data)
        }
    }

    fn select(&mut self, id: InstrumentId, retain_previous: bool) {
        if let Some(index) = self.aliases.iter().position(|(alias, _)| *alias == id) {
            let (_, data) = self.aliases.remove(index);
            let previous_id = std::mem::replace(&mut self.instrument_id, id);
            let previous = std::mem::replace(&mut self.latest, data);
            if retain_previous {
                self.aliases.push((previous_id, previous));
            }
        }
    }

    // Returns false when the strike entry should be evicted from the buffer
    fn remove(&mut self, id: InstrumentId) -> bool {
        if self.instrument_id != id {
            self.aliases.retain(|(alias, _)| *alias != id);
            return true;
        }

        if let Some((alias, observations)) = self.aliases.pop() {
            self.instrument_id = alias;
            self.latest = observations;
            return true;
        }

        self.latest.trade.is_none()
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        data::greeks::OptionGreekValues, enums::AggressorSide, identifiers::TradeId,
        types::Quantity,
    };
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;
    use crate::option_chains::fixtures::*;

    const INITIAL_REBALANCE_TS: UnixNanos = UnixNanos::new(1_000_000_000_000_000_000);

    proptest! {
        #[rstest]
        fn trade_and_quote_observations_are_independent(
            price in 1_u32..100_000,
            ts_event in 2_u64..1_000_000,
            quote_first in any::<bool>(),
        ) {
            let (mut agg, call_id, _) = make_aggregator();
            let strike = Price::from("50000");
            let quote = make_quote(call_id, "100.00", "101.00");
            let trade = TradeTick::new(
                call_id,
                Price::from(price.to_string()),
                Quantity::from("2"),
                AggressorSide::Buy,
                TradeId::new("current"),
                UnixNanos::from(ts_event),
                UnixNanos::from(ts_event + 1),
            );
            if quote_first {
                agg.update_quote(&quote);
            }
            prop_assert!(agg.update_trade(&trade));
            let trade_only = agg.snapshot(trade.ts_init);
            let entry = trade_only.get_call(&strike).expect("trade creates the strike");
            prop_assert_eq!(entry.quote, quote_first.then_some(quote));
            prop_assert_eq!(entry.trade, Some(trade));
            prop_assert_eq!(entry.greeks, None);

            let stale = TradeTick {
                price: Price::from("0.5"),
                ts_event: UnixNanos::from(ts_event - 1),
                ts_init: UnixNanos::from(ts_event + 2),
                ..trade
            };
            prop_assert!(!agg.update_trade(&stale));
            if !quote_first {
                agg.update_quote(&quote);
            }
            let slice = agg.snapshot(stale.ts_init);
            let entry = slice.get_call(&strike).expect("strike retains both observations");
            prop_assert_eq!(entry.quote, Some(quote));
            prop_assert_eq!(entry.trade, Some(trade));
            prop_assert_eq!(slice.ts_event, trade.ts_event);

            let expiration = agg.series_id().expiration_ns;
            let late = TradeTick {
                ts_event: expiration - DurationNanos::new(1),
                ts_init: expiration,
                ..trade
            };
            prop_assert!(!agg.update_trade(&late));
        }

        #[rstest]
        fn explicit_percentage_ranges_rebalance_within_the_same_atm_strike(
            offset in 0_u32..40,
        ) {
            let instruments = [
                ("BTC-20240101-990-C.DERIBIT", "990"),
                ("BTC-20240101-1010-C.DERIBIT", "1010"),
                ("BTC-20240101-1110-C.DERIBIT", "1110"),
            ]
            .into_iter()
            .map(|(id, strike)| (InstrumentId::from(id), (Price::from(strike), OptionKind::Call)))
            .collect();
            let far = InstrumentId::from("BTC-20240101-1110-C.DERIBIT");
            let mut tracker = AtmTracker::new();
            tracker.set_initial_price(Price::from("1009"));
            let mut agg = OptionChainAggregator::new(
                make_series_id(),
                StrikeRange::AtmPercent { pct: 0.1 },
                tracker,
                instruments,
            );
            prop_assert_eq!(agg.last_atm_strike, Some(Price::from("1010")));
            prop_assert!(!agg.active_ids().contains(&far));

            let reference = Price::from((1010 + offset).to_string());
            let timestamp = UnixNanos::from(1);
            prop_assert!(agg.update_reference(reference, timestamp));
            let action = agg.check_reference_rebalance().expect("upper bound crosses 1110");
            prop_assert_eq!(action.add.as_slice(), &[far]);
            prop_assert!(action.remove.is_empty());
            agg.apply_rebalance(&action, timestamp);
            prop_assert!(agg.active_ids().contains(&far));
            prop_assert_eq!(agg.last_atm_strike, Some(Price::from("1010")));
        }
    }

    #[rstest]
    fn test_observations_from_different_contracts_do_not_mix() {
        let (mut agg, call_id, _) = make_aggregator();
        let alias_id = InstrumentId::from("BTC-20240101-50000-C2.DERIBIT");
        let strike = Price::from("50000");
        let quote = make_quote(call_id, "100.00", "101.00");

        let greeks = OptionGreeks {
            instrument_id: call_id,
            greeks: OptionGreekValues {
                delta: 0.4,
                ..Default::default()
            },
            ..Default::default()
        };

        let trade = TradeTick::new(
            alias_id,
            Price::from("102.00"),
            Quantity::from("1"),
            AggressorSide::Buy,
            TradeId::from("alias"),
            2.into(),
            3.into(),
        );

        assert!(agg.add_instrument(alias_id, strike, OptionKind::Call));
        agg.update_quote(&quote);
        agg.update_greeks(&greeks);
        assert!(agg.update_trade(&trade));
        agg.update_greeks(&greeks);

        let slice = agg.snapshot(trade.ts_init);
        let entry = slice.get_call(&strike).unwrap();
        assert_eq!(entry.quote, None);
        assert_eq!(entry.trade, Some(trade));
        assert_eq!(entry.greeks, None);

        let alias_quote = make_quote(alias_id, "102.00", "103.00");
        agg.update_quote(&quote);

        let stale = TradeTick {
            price: Price::from("98.00"),
            ts_event: 1.into(),
            ..trade
        };

        assert!(!agg.update_trade(&stale));

        let slice = agg.snapshot(trade.ts_init);
        let entry = slice.get_call(&strike).unwrap();
        assert_eq!(entry.quote, Some(quote));
        assert_eq!(entry.trade, None);
        assert_eq!(entry.greeks, Some(greeks));

        agg.update_quote(&alias_quote);
        let slice = agg.snapshot(trade.ts_init);
        let entry = slice.get_call(&strike).unwrap();
        assert_eq!(entry.quote, Some(alias_quote));
        assert_eq!(entry.trade, Some(trade));
        assert_eq!(entry.greeks, None);

        assert!(agg.remove_instrument(&alias_id));
        let slice = agg.snapshot(trade.ts_init);
        let entry = slice.get_call(&strike).unwrap();
        assert_eq!(entry.quote, Some(quote));
        assert_eq!(entry.trade, None);
        assert_eq!(entry.greeks, Some(greeks));

        assert!(agg.add_instrument(alias_id, strike, OptionKind::Call));
        agg.update_quote(&alias_quote);
        let slice = agg.snapshot(trade.ts_init);
        let entry = slice.get_call(&strike).unwrap();
        assert_eq!(entry.quote, Some(alias_quote));
        assert_eq!(entry.trade, None);
        assert_eq!(entry.greeks, None);
    }

    #[rstest]
    fn test_relisted_contract_clears_retained_quote_and_greeks() {
        let (mut agg, call_id, _) = make_aggregator();
        let sibling_id = InstrumentId::from("BTC-20240101-50000-C2.DERIBIT");
        let strike = Price::from("50000");
        let quote = make_quote(call_id, "100.00", "101.00");

        let greeks = OptionGreeks {
            instrument_id: call_id,
            underlying_price: Some(50_000.0),
            ..Default::default()
        };

        let trade = TradeTick::new(
            call_id,
            Price::from("99.00"),
            Quantity::from("1"),
            AggressorSide::Buy,
            TradeId::from("relisted"),
            2.into(),
            2.into(),
        );

        assert!(agg.add_instrument(sibling_id, strike, OptionKind::Call));
        agg.update_quote(&quote);
        agg.update_greeks(&greeks);
        assert!(agg.remove_instrument(&call_id));

        let retired = agg.snapshot(1.into());
        let entry = retired.get_call(&strike).unwrap();
        assert_eq!(entry.quote, Some(quote));
        assert_eq!(entry.greeks, Some(greeks));
        assert_eq!(entry.trade, None);

        assert!(agg.add_instrument(call_id, strike, OptionKind::Call));
        assert!(agg.update_trade(&trade));

        let relisted = agg.snapshot(trade.ts_init);
        let entry = relisted.get_call(&strike).unwrap();
        assert_eq!(entry.quote, None);
        assert_eq!(entry.greeks, None);
        assert_eq!(entry.trade, Some(trade));
    }

    #[rstest]
    fn test_remove_instrument_evicts_trade_entry_with_sibling() {
        let (mut agg, call_id, _) = make_aggregator();
        let sibling_id = InstrumentId::from("BTC-20240101-50000-C2.DERIBIT");
        let strike = Price::from("50000");

        let trade = TradeTick::new(
            call_id,
            Price::from("99.00"),
            Quantity::from("1"),
            AggressorSide::Buy,
            TradeId::from("retiring"),
            2.into(),
            2.into(),
        );

        assert!(agg.add_instrument(sibling_id, strike, OptionKind::Call));
        assert!(agg.update_trade(&trade));
        assert_eq!(
            agg.snapshot(trade.ts_init).get_call(&strike).unwrap().trade,
            Some(trade)
        );

        assert!(agg.remove_instrument(&call_id));
        assert!(agg.snapshot(3.into()).get_call(&strike).is_none());
        assert!(agg.call_buffer.is_empty());
    }

    #[rstest]
    fn test_remove_instrument_prunes_non_primary_alias() {
        let (mut agg, call_id, _) = make_aggregator();
        let alias_id = InstrumentId::from("BTC-20240101-50000-C2.DERIBIT");
        let sibling_id = InstrumentId::from("BTC-20240101-50000-C3.DERIBIT");
        let strike = Price::from("50000");
        let call_quote = make_quote(call_id, "100.00", "101.00");

        let alias_trade = TradeTick::new(
            alias_id,
            Price::from("102.00"),
            Quantity::from("1"),
            AggressorSide::Buy,
            TradeId::from("alias-primary"),
            2.into(),
            2.into(),
        );

        assert!(agg.add_instrument(alias_id, strike, OptionKind::Call));
        assert!(agg.add_instrument(sibling_id, strike, OptionKind::Call));
        agg.update_quote(&call_quote);
        assert!(agg.update_trade(&alias_trade));

        assert!(agg.remove_instrument(&call_id));
        assert_eq!(
            agg.snapshot(3.into()).get_call(&strike).unwrap().trade,
            Some(alias_trade)
        );

        assert!(agg.remove_instrument(&alias_id));
        assert!(agg.snapshot(4.into()).get_call(&strike).is_none());
        assert!(agg.call_buffer.is_empty());
    }

    #[rstest]
    fn test_explicit_delta_fallback_moves_with_unchanged_discovery_membership() {
        let strikes: Vec<_> = (45_000..=55_000)
            .step_by(1_000)
            .map(|strike| Price::from(strike.to_string()))
            .collect();

        let instruments: HashMap<_, _> = strikes
            .iter()
            .map(|&strike| {
                let id = InstrumentId::from(format!("BTC-20240101-{strike}-C.DERIBIT"));
                (id, (strike, OptionKind::Call))
            })
            .collect();

        let mut tracker = AtmTracker::new();
        tracker.set_initial_price(strikes[0]);

        let mut agg = OptionChainAggregator::new(
            make_series_id(),
            StrikeRange::Delta {
                target: 0.3,
                tolerance: 0.05,
            },
            tracker,
            instruments.clone(),
        );

        for id in instruments.into_keys() {
            agg.update_quote(&make_quote(id, "100.00", "101.00"));
        }

        assert_eq!(agg.snapshot(1.into()).strikes(), strikes[..6]);

        assert!(agg.update_reference(strikes[10], 2.into()));
        let action = agg.check_reference_rebalance().unwrap();
        agg.apply_rebalance(&action, 2.into());
        let slice = agg.snapshot(2.into());

        assert!(action.add.is_empty());
        assert!(action.remove.is_empty());
        assert_eq!(slice.atm_strike, Some(strikes[10]));
        assert_eq!(slice.strikes(), strikes[5..]);
    }

    #[rstest]
    fn test_pending_greeks_consumed_on_first_quote() {
        let (mut agg, call_id, _) = make_aggregator();

        let greeks = OptionGreeks {
            instrument_id: call_id,
            greeks: OptionGreekValues {
                delta: 0.55,
                ..Default::default()
            },
            ts_event: UnixNanos::from(20),
            ts_init: UnixNanos::from(25),
            ..Default::default()
        };

        agg.update_greeks(&greeks);
        assert_eq!(agg.pending_greeks.len(), 1);

        let pending_slice = agg.snapshot(UnixNanos::from(30));
        assert!(pending_slice.is_empty());
        assert_eq!(pending_slice.ts_event, UnixNanos::from(20));
        assert_eq!(pending_slice.ts_init, UnixNanos::from(30));

        let quote = make_quote(call_id, "100.00", "101.00");
        agg.update_quote(&quote);
        assert!(agg.pending_greeks.is_empty());

        let slice = agg.snapshot(UnixNanos::from(40));
        let strike = Price::from("50000");
        assert_eq!(agg.call_buffer.len(), 1);
        assert!(agg.put_buffer.is_empty());
        assert_eq!(slice.get_call_quote(&strike), Some(&quote));
        assert_eq!(slice.get_call_greeks(&strike), Some(&greeks));
        assert_eq!(slice.ts_event, UnixNanos::from(20));
        assert_eq!(slice.ts_init, UnixNanos::from(40));
    }

    #[rstest]
    fn test_remove_instrument_cleans_pending_greeks() {
        let (mut agg, call_id, _) = make_aggregator();
        let greeks = OptionGreeks {
            instrument_id: call_id,
            greeks: OptionGreekValues {
                delta: 0.55,
                ..Default::default()
            },
            ..Default::default()
        };
        agg.update_greeks(&greeks);
        assert_eq!(agg.pending_greeks.len(), 1);

        assert!(agg.remove_instrument(&call_id));
        assert!(agg.pending_greeks.is_empty());
    }

    #[rstest]
    fn test_delta_pending_only_greeks_eligible() {
        let strikes = [45000, 50000, 55000];
        let mut agg = make_delta_aggregator(&strikes, 0.30, 0.03);
        set_atm_via_greeks(&mut agg, 50000.0);
        agg.recompute_active_set();

        feed_quote_and_greeks(&mut agg, 45000, OptionKind::Call, 0.55);
        feed_quote_and_greeks(&mut agg, 45000, OptionKind::Put, -0.55);
        feed_quote_and_greeks(&mut agg, 50000, OptionKind::Call, 0.55);
        feed_quote_and_greeks(&mut agg, 50000, OptionKind::Put, -0.55);
        feed_quote_and_greeks(&mut agg, 55000, OptionKind::Put, -0.55);

        // Greeks arrive before any quote, so they land in pending_greeks.
        agg.update_greeks(&OptionGreeks {
            instrument_id: option_id(55000, OptionKind::Call),
            greeks: OptionGreekValues {
                delta: 0.30,
                ..Default::default()
            },
            ..Default::default()
        });

        assert_eq!(agg.pending_greeks.len(), 1);

        let slice = agg.snapshot(1.into());
        assert!(slice.calls.is_empty());
        assert_eq!(
            slice.puts.keys().copied().collect::<Vec<_>>(),
            [Price::from("55000")]
        );
    }

    fn rebalanced_aggregator(cooldown_secs: u64) -> OptionChainAggregator {
        let mut agg = make_multi_strike_aggregator();
        agg.hysteresis = 0.0;
        agg.cooldown_ns = DurationNanos::from_secs(cooldown_secs);
        apply_initial_rebalance(&mut agg, INITIAL_REBALANCE_TS);
        agg
    }

    #[rstest]
    fn test_check_rebalance_atm_unchanged_returns_none() {
        let mut agg = rebalanced_aggregator(0);
        assert_eq!(agg.last_atm_strike, Some(Price::from("50000")));

        set_atm_via_greeks(&mut agg, 50200.0);
        assert_eq!(agg.check_rebalance(INITIAL_REBALANCE_TS), None);
    }

    #[rstest]
    #[case::before(1, false)]
    #[case::after(6, true)]
    fn test_cooldown_without_hysteresis(#[case] elapsed_secs: u64, #[case] allowed: bool) {
        let mut agg = rebalanced_aggregator(5);
        set_atm_via_greeks(&mut agg, 55000.0);

        let now = INITIAL_REBALANCE_TS + DurationNanos::from_secs(elapsed_secs);
        assert_eq!(agg.check_rebalance(now).is_some(), allowed);
    }

    #[rstest]
    #[case::same_strike(51000.0, false)]
    #[case::below_threshold(51499.99, false)]
    #[case::above_threshold(52000.0, true)]
    fn test_hysteresis_without_cooldown(#[case] forward: f64, #[case] allowed: bool) {
        let mut agg = make_call_aggregator();
        agg.cooldown_ns = DurationNanos::default();
        apply_initial_rebalance(&mut agg, INITIAL_REBALANCE_TS);
        assert_eq!(agg.last_atm_strike, Some(Price::from("50000")));

        set_atm_via_greeks(&mut agg, forward);
        let action = agg.check_rebalance(INITIAL_REBALANCE_TS);
        if allowed {
            let action = action.unwrap();
            assert!(action.add.is_empty());
            assert_eq!(action.remove, [option_id(47500, OptionKind::Call)]);
        } else {
            assert_eq!(action, None);
        }
    }

    #[rstest]
    #[case::zero_hysteresis(51499.99)]
    #[case::next_strike(52500.0)]
    #[case::zero_cooldown(55000.0)]
    fn test_rebalance_without_guards(#[case] forward: f64) {
        let mut agg = rebalanced_aggregator(0);

        set_atm_via_greeks(&mut agg, forward);
        let shift = agg.check_rebalance(INITIAL_REBALANCE_TS).unwrap();
        assert!(shift.add.contains(&option_id(55000, OptionKind::Call)));
        assert!(shift.remove.contains(&option_id(47500, OptionKind::Put)));
    }

    #[rstest]
    fn test_add_instrument_available_for_immediate_rebalance() {
        let mut agg = rebalanced_aggregator(0);
        assert_instruments(agg.instrument_ids(), &[47500, 50000, 52500]);

        let id = option_id(57500, OptionKind::Call);
        assert!(agg.add_instrument(id, Price::from("57500"), OptionKind::Call));
        assert!(!agg.active_ids().contains(&id));

        set_atm_via_greeks(&mut agg, 57500.0);
        let action = agg.check_rebalance(INITIAL_REBALANCE_TS).unwrap();
        agg.apply_rebalance(&action, INITIAL_REBALANCE_TS);

        let mut expected: HashSet<_> = instruments(&[55000]).into_keys().collect();
        expected.insert(id);
        assert_eq!(agg.active_ids(), &expected);
    }

    #[rstest]
    fn test_apply_rebalance_cleans_buffers() {
        let mut agg = rebalanced_aggregator(0);
        assert_instruments(agg.instrument_ids(), &[47500, 50000, 52500]);

        let call = option_id(47500, OptionKind::Call);

        let quote = QuoteTick {
            ts_event: UnixNanos::from(20),
            ts_init: UnixNanos::from(25),
            ..make_quote(call, "100.00", "101.00")
        };

        let retained = option_id(52500, OptionKind::Call);
        let retained_quote = make_quote(retained, "20.00", "21.00");
        agg.update_quote(&quote);
        agg.update_quote(&retained_quote);
        assert_eq!(agg.call_buffer.len(), 2);
        assert!(agg.put_buffer.is_empty());

        let put = option_id(47500, OptionKind::Put);
        let put_quote = make_quote(put, "5.00", "6.00");
        agg.update_quote(&put_quote);

        let removed_greeks = OptionGreeks {
            instrument_id: option_id(50000, OptionKind::Call),
            ..Default::default()
        };

        let retained_greeks = OptionGreeks {
            instrument_id: option_id(52500, OptionKind::Put),
            ..Default::default()
        };

        agg.update_greeks(&removed_greeks);
        agg.update_greeks(&retained_greeks);
        assert_eq!(agg.put_buffer.len(), 1);
        assert_eq!(agg.pending_greeks.len(), 2);

        set_atm_via_greeks(&mut agg, 55000.0);
        let shift = agg.check_rebalance(INITIAL_REBALANCE_TS).unwrap();
        agg.apply_rebalance(&shift, INITIAL_REBALANCE_TS);
        assert_instruments(agg.instrument_ids(), &[52500, 55000]);
        let slice = agg.snapshot(30.into());

        assert_eq!(agg.call_buffer.len(), 1);
        assert!(agg.put_buffer.is_empty());
        assert_eq!(
            agg.pending_greeks,
            HashMap::from([(retained_greeks.instrument_id, retained_greeks)])
        );
        assert_eq!(slice.get_call_quote(&Price::from("47500")), None);
        assert_eq!(
            slice.get_call_quote(&Price::from("52500")),
            Some(&retained_quote)
        );
        assert_eq!(slice.ts_event, UnixNanos::from(20));
        assert_eq!(slice.ts_init, UnixNanos::from(30));
    }
}
