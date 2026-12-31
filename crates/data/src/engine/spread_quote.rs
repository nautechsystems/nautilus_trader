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

use nautilus_common::{greeks::GreeksCalculator, messages::data::SpreadQuoteParams};
use nautilus_model::instruments::tick_scheme::tick_scheme_rule_from_name;

use super::{
    BAR_AGGREGATOR_PRIORITY, DataCommand, DataEngine, Debug, GENERIC_SPREAD_ID_SEPARATOR,
    Instrument, InstrumentAny, InstrumentId, QuoteTick, Rc, RefCell, SpreadQuoteAggregator,
    SpreadQuoteHandler, SubscribeCommand, SubscribeQuotes, TypedHandler, UUID4, UnsubscribeQuotes,
    log_error_on_cache_insert, msgbus, parse_generic_spread_id_legs, switchboard,
};
use crate::aggregation::{
    FixedTickSchemeRounder, GreeksVegaProvider, InstrumentPriceRounder, SpreadPriceRounder,
    TickSchemePriceRounder,
};

impl DataEngine {
    pub(super) fn subscribe_spread_quotes(
        &mut self,
        cmd: &SubscribeQuotes,
        acquire: bool,
    ) -> anyhow::Result<()> {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("spread quote routing has one instrument per member");
        let params = SpreadQuoteParams::from_params(cmd.params.as_ref())?;

        if let Some(state) = self.spread_quote_states.get_mut(&instrument_id) {
            state.owners += usize::from(acquire);
            let sources = state.sources.clone();
            for source in sources {
                self.retry_source_subscription(source);
            }

            return Ok(());
        }

        let Some(instrument) = self.cache.borrow().instrument(&instrument_id).cloned() else {
            log::error!(
                "Cannot create spread quote aggregator: no instrument found for {instrument_id}",
            );
            return Ok(());
        };

        let Some(legs) = spread_instrument_legs(&instrument) else {
            log::error!(
                "Cannot create spread quote aggregator: invalid spread legs for {instrument_id}",
            );
            return Ok(());
        };

        if legs.len() <= 1 {
            log::error!(
                "Cannot create spread quote aggregator: spread instrument {instrument_id} should have more than one leg",
            );
            return Ok(());
        }

        let rounder = match spread_price_rounder(&instrument) {
            Ok(rounder) => rounder,
            Err(e) => {
                log::error!("Cannot create spread quote aggregator for {instrument_id}: {e}");
                return Ok(());
            }
        };

        let cache = Rc::clone(&self.cache);

        let handler = Box::new(move |quote: QuoteTick| {
            let exchange_endpoint = format!(
                "SimulatedExchange.process_new_quote.{}",
                quote.instrument_id.venue
            );
            let exchange_endpoint = exchange_endpoint.into();
            if msgbus::has_quote_endpoint(exchange_endpoint) {
                msgbus::send_quote(exchange_endpoint, &quote);
            }

            if let Err(e) = cache.borrow_mut().add_quote(quote) {
                log_error_on_cache_insert(&e);
            }

            let topic = switchboard::get_quotes_topic(quote.instrument_id);
            msgbus::publish_quote(topic, &quote);
        });

        let mut aggregator = SpreadQuoteAggregator::new(
            instrument_id,
            &legs,
            matches!(
                instrument,
                InstrumentAny::FuturesSpread(_) | InstrumentAny::CryptoFuturesSpread(_)
            ),
            instrument.price_precision(),
            instrument.size_precision(),
            handler,
            Rc::clone(&self.clock),
            false,
            params.update_interval_seconds,
            params.quote_build_delay,
            params.disable_vega_pricing,
            params.vega_pricing_timeout_seconds,
            Some(Box::new(GreeksVegaProvider {
                calculator: GreeksCalculator::new(Rc::clone(&self.cache), Rc::clone(&self.clock)),
                cache: Rc::clone(&self.cache),
                leg_ids: legs.iter().map(|(leg_id, _)| *leg_id).collect(),
            })),
            Some(rounder),
        );
        aggregator.set_max_quote_age_ns(params.max_quote_age_ns);
        let aggregator = Rc::new(RefCell::new(aggregator));

        let mut handlers = Vec::with_capacity(legs.len());
        for (leg_id, _) in &legs {
            let topic = switchboard::get_quotes_topic(*leg_id);

            let handler =
                TypedHandler::new(SpreadQuoteHandler::new(&aggregator, instrument_id, *leg_id));
            msgbus::subscribe_quotes(topic.into(), handler.clone(), Some(BAR_AGGREGATOR_PRIORITY));
            handlers.push((*leg_id, handler));
        }

        aggregator
            .borrow_mut()
            .start_timer(Some(Rc::clone(&aggregator)));
        aggregator.borrow_mut().set_running(true);

        let source_commands = legs
            .into_iter()
            .map(|(leg_id, _)| {
                SubscribeCommand::Quotes(SubscribeQuotes::new(
                    leg_id,
                    cmd.client_id,
                    cmd.venue,
                    UUID4::new(),
                    cmd.ts_init,
                    Some(cmd.command_id),
                    cmd.params.clone(),
                ))
            })
            .collect::<Vec<_>>();

        self.spread_quote_states.insert(
            instrument_id,
            SpreadQuoteState {
                aggregator,
                handlers,
                owners: 1,
                sources: source_commands.clone(),
            },
        );

        for source_command in source_commands {
            self.execute(DataCommand::Subscribe(source_command));
        }

        Ok(())
    }

    // An active aggregator rounds on the latest instrument. One that yields no grid leaves the
    // previous grid in place.
    pub(super) fn update_spread_quote_instrument(&self, instrument: &InstrumentAny) {
        let instrument_id = instrument.id();
        let Some(state) = self.spread_quote_states.get(&instrument_id) else {
            return;
        };

        match spread_price_rounder(instrument) {
            Ok(rounder) => state.aggregator.borrow_mut().set_instrument_grid(
                instrument.price_precision(),
                instrument.size_precision(),
                rounder,
            ),
            Err(e) => {
                log::error!("Cannot update spread quote aggregator for {instrument_id}: {e}");
            }
        }
    }

    pub(super) fn unsubscribe_spread_quotes(&mut self, cmd: &UnsubscribeQuotes) {
        let instrument_id = cmd
            .single_instrument_id()
            .expect("spread quote routing has one instrument per member");

        let Some(state) = self.spread_quote_states.get_mut(&instrument_id) else {
            log::warn!("Cannot unsubscribe spread quotes for {instrument_id}: not subscribed");
            return;
        };

        if state.owners > 1 {
            state.owners -= 1;
            return;
        }

        let Some(sources) = self.stop_spread_quote_aggregation(instrument_id) else {
            return;
        };

        for source in sources {
            let correlation_id = source.correlation_id();
            self.release_source_subscription(source, cmd.ts_init, correlation_id);
        }
    }

    pub(super) fn stop_spread_quote_aggregation(
        &mut self,
        spread_instrument_id: InstrumentId,
    ) -> Option<Vec<SubscribeCommand>> {
        let Some(state) = self.spread_quote_states.remove(&spread_instrument_id) else {
            log::warn!("Cannot stop spread quote aggregation: no state for {spread_instrument_id}");
            return None;
        };

        state.aggregator.borrow_mut().stop_timer();
        state.aggregator.borrow_mut().set_running(false);

        for (leg_id, handler) in state.handlers {
            let topic = switchboard::get_quotes_topic(leg_id);
            msgbus::unsubscribe_quotes(topic.into(), &handler);
        }

        Some(state.sources)
    }
}

fn spread_instrument_legs(instrument: &InstrumentAny) -> Option<Vec<(InstrumentId, i64)>> {
    if !instrument.is_spread() {
        return None;
    }

    let instrument_id = instrument.id();
    let symbol = instrument_id.symbol.as_str();
    if !symbol.contains(GENERIC_SPREAD_ID_SEPARATOR) {
        return Some(vec![(instrument_id, 1)]);
    }

    parse_generic_spread_id_legs(&instrument_id).ok()
}

fn spread_price_rounder(instrument: &InstrumentAny) -> anyhow::Result<Box<dyn SpreadPriceRounder>> {
    let scheme = instrument
        .tick_scheme()
        .and_then(|name| tick_scheme_rule_from_name(name.as_str()));
    let grid: Box<dyn SpreadPriceRounder> = match scheme {
        Some(scheme) => Box::new(TickSchemePriceRounder::new(scheme)),
        None => Box::new(FixedTickSchemeRounder::new(
            instrument.price_increment(),
            instrument.price_precision(),
        )?),
    };

    Ok(Box::new(InstrumentPriceRounder {
        grid,
        min_price: instrument.min_price(),
        max_price: instrument.max_price(),
    }))
}

#[derive(Debug)]
pub(super) struct SpreadQuoteState {
    pub(super) aggregator: Rc<RefCell<SpreadQuoteAggregator>>,
    handlers: Vec<(InstrumentId, TypedHandler<QuoteTick>)>,
    owners: usize,
    sources: Vec<SubscribeCommand>,
}
