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

use ahash::AHashMap;
use indexmap::IndexMap;
use nautilus_model::types::fixed::check_float_precision;

use super::{
    Cache, DataEngine, InstrumentId, Quantity, QuoteTick, SyntheticInstrument, TradeTick, msgbus,
    switchboard,
};

impl DataEngine {
    /// Returns all synthetic instrument IDs for which quote subscriptions exist.
    #[must_use]
    pub fn subscribed_synthetic_quotes(&self) -> Vec<InstrumentId> {
        self.synthetic_quotes.owners.keys().copied().collect()
    }

    /// Returns all synthetic instrument IDs for which trade subscriptions exist.
    #[must_use]
    pub fn subscribed_synthetic_trades(&self) -> Vec<InstrumentId> {
        self.synthetic_trades.owners.keys().copied().collect()
    }

    pub(super) fn publish_synthetic_quotes(&mut self, update: QuoteTick) {
        if self.synthetic_quotes.owners.is_empty() {
            return;
        }

        self.synthetic_quotes.refresh(&self.cache.borrow());

        for id in self.synthetic_quotes.for_component(&update.instrument_id) {
            if let Some(quote) = self.synthetic_quote_from_update(id, update) {
                let topic = switchboard::get_quotes_topic(*id);
                msgbus::publish_quote(topic, &quote);
            }
        }
    }

    fn synthetic_quote_from_update(
        &self,
        id: &InstrumentId,
        update: QuoteTick,
    ) -> Option<QuoteTick> {
        let cache = self.cache.borrow();
        let synthetic = self
            .synthetic_quotes
            .resolve(&cache, id, &update.instrument_id)?;
        let mut inputs = Vec::with_capacity(synthetic.components.len());

        for instrument_id in &synthetic.components {
            let (bid_price, ask_price) = if *instrument_id == update.instrument_id {
                (update.bid_price, update.ask_price)
            } else {
                let Some(component_quote) = cache.quote(instrument_id) else {
                    log::warn!(
                        "Cannot calculate synthetic instrument {} price, no quotes for {} yet",
                        synthetic.id,
                        instrument_id,
                    );
                    return None;
                };

                (component_quote.bid_price, component_quote.ask_price)
            };

            if let Err(e) = check_float_precision(bid_price.precision.max(ask_price.precision)) {
                log::warn!(
                    "Cannot calculate synthetic instrument {} quote from {instrument_id}: {e}",
                    synthetic.id,
                );
                return None;
            }

            inputs.push((bid_price.as_f64(), ask_price.as_f64()));
        }

        let (bid_price, ask_price) = match synthetic.calculate_quote(&inputs) {
            Ok(price) => price,
            Err(e) => {
                log::error!(
                    "Cannot calculate synthetic instrument {} quote: {e}",
                    synthetic.id
                );
                return None;
            }
        };

        let size_one = synthetic_size();

        Some(QuoteTick::new(
            synthetic.id,
            bid_price,
            ask_price,
            size_one,
            size_one,
            update.ts_event,
            self.clock.borrow().timestamp_ns(),
        ))
    }

    pub(super) fn publish_synthetic_trades(&mut self, update: TradeTick) {
        if self.synthetic_trades.owners.is_empty() {
            return;
        }

        self.synthetic_trades.refresh(&self.cache.borrow());

        for id in self.synthetic_trades.for_component(&update.instrument_id) {
            if let Some(trade) = self.synthetic_trade_from_update(id, update) {
                let topic = switchboard::get_trades_topic(*id);
                msgbus::publish_trade(topic, &trade);
            }
        }
    }

    fn synthetic_trade_from_update(
        &self,
        id: &InstrumentId,
        update: TradeTick,
    ) -> Option<TradeTick> {
        let cache = self.cache.borrow();
        let synthetic = self
            .synthetic_trades
            .resolve(&cache, id, &update.instrument_id)?;
        let mut inputs = Vec::with_capacity(synthetic.components.len());

        for instrument_id in &synthetic.components {
            let price = if *instrument_id == update.instrument_id {
                update.price
            } else {
                let Some(component_trade) = cache.trade(instrument_id) else {
                    log::warn!(
                        "Cannot calculate synthetic instrument {} price, no trades for {} yet",
                        synthetic.id,
                        instrument_id,
                    );
                    return None;
                };

                component_trade.price
            };

            if let Err(e) = check_float_precision(price.precision) {
                log::warn!(
                    "Cannot calculate synthetic instrument {} trade from {instrument_id}: {e}",
                    synthetic.id,
                );
                return None;
            }

            inputs.push(price.as_f64());
        }

        let price = match synthetic.calculate(&inputs) {
            Ok(price) => price,
            Err(e) => {
                log::error!(
                    "Cannot calculate synthetic instrument {} trade price: {e}",
                    synthetic.id
                );
                return None;
            }
        };

        Some(TradeTick::new(
            synthetic.id,
            price,
            synthetic_size(),
            update.aggressor_side,
            update.trade_id,
            update.ts_event,
            self.clock.borrow().timestamp_ns(),
        ))
    }
}

#[derive(Debug, Default)]
pub(super) struct SyntheticFeeds {
    owners: IndexMap<InstrumentId, usize>,
    by_component: AHashMap<InstrumentId, Vec<InstrumentId>>,
    revision: Option<u64>,
}

impl SyntheticFeeds {
    pub(super) fn subscribe(&mut self, cache: &Cache, ids: &[InstrumentId], tick_type: &str) {
        for &id in ids {
            if let Err(e) = cache.try_synthetic(&id) {
                log::error!("Cannot subscribe to `{tick_type}` data for synthetic instrument: {e}");
                continue;
            }

            let owners = self.owners.entry(id).or_default();
            *owners += 1;

            if *owners == 1 {
                self.revision = None;
            }
        }
    }

    pub(super) fn unsubscribe(&mut self, ids: &[InstrumentId], tick_type: &str) {
        for id in ids {
            let Some(owners) = self.owners.get_mut(id) else {
                log::warn!("Cannot unsubscribe from synthetic `{tick_type}` data: not subscribed");
                continue;
            };

            *owners -= 1;

            if *owners == 0 {
                self.owners.shift_remove(id);
                self.revision = None;
            }
        }

        if self.owners.is_empty() {
            self.by_component.clear();
        }
    }

    fn for_component(&self, component: &InstrumentId) -> &[InstrumentId] {
        self.by_component.get(component).map_or(&[], Vec::as_slice)
    }

    fn resolve<'a>(
        &self,
        cache: &'a Cache,
        id: &InstrumentId,
        component: &InstrumentId,
    ) -> Option<&'a SyntheticInstrument> {
        let synthetic = cache.synthetic(id)?;

        // A synchronous subscriber can replace a later synthetic during publication.
        if self.revision != Some(cache.synthetics_revision())
            && !synthetic.components.contains(component)
        {
            return None;
        }

        Some(synthetic)
    }

    fn refresh(&mut self, cache: &Cache) {
        let revision = cache.synthetics_revision();
        if self.revision == Some(revision) {
            return;
        }

        self.by_component.clear();

        for id in self.owners.keys() {
            let Some(synthetic) = cache.synthetic(id) else {
                continue;
            };

            for component in &synthetic.components {
                self.by_component.entry(*component).or_default().push(*id);
            }
        }

        self.revision = Some(revision);
    }
}

pub(super) fn synthetic_size() -> Quantity {
    Quantity::from(1)
}
