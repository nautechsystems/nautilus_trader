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

use std::{cell::RefCell, fmt::Debug, rc::Rc};

use nautilus_common::{
    messages::data::{
        SubscribeBars, SubscribeCommand, SubscribeIndexPrices, SubscribeMarkPrices,
        SubscribeQuotes, SubscribeTrades, UnsubscribeCommand,
    },
    msgbus::{self, TypedHandler, switchboard},
};
use nautilus_core::{UUID4, UnixNanos, WeakCell};
use nautilus_model::{
    data::{Bar, IndexPriceUpdate, MarkPriceUpdate, OptionChainReference, QuoteTick, TradeTick},
    enums::PriceType,
    types::Price,
};
use ustr::Ustr;

use super::OptionChainManager;

pub(super) struct ReferenceSubscription {
    pub(super) command: Option<SubscribeCommand>,
    last_timestamp: Option<(UnixNanos, UnixNanos)>,
    unsubscribe: Option<Box<dyn FnOnce()>>,
}

impl Debug for ReferenceSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ReferenceSubscription))
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

impl ReferenceSubscription {
    pub(super) fn new(
        source: OptionChainReference,
        manager: &Rc<RefCell<OptionChainManager>>,
        handler_id: Ustr,
        priority: u32,
        ts_init: UnixNanos,
    ) -> Self {
        let command_id = UUID4::new();
        let manager = WeakCell::from(Rc::downgrade(manager));

        macro_rules! subscribe {
            ($topic:expr, $command:expr, $sub:path, $unsub:path, $extract:expr) => {{
                let topic = $topic;
                let observe = $extract;
                let handler = TypedHandler::from_with_id(handler_id, move |event| {
                    if let Some((price, ts_event, ts_init)) = observe(event)
                        && let Some(manager) = manager.upgrade()
                    {
                        manager
                            .borrow_mut()
                            .handle_reference(price, ts_event, ts_init);
                    }
                });
                $sub(topic.into(), handler.clone(), Some(priority));
                Self {
                    command: Some($command),
                    last_timestamp: None,
                    unsubscribe: Some(Box::new(move || $unsub(topic.into(), &handler))),
                }
            }};
        }

        match source {
            OptionChainReference::Price {
                instrument_id,
                price_type,
            } => {
                let venue = Some(instrument_id.venue);

                match price_type {
                    PriceType::Bid | PriceType::Ask | PriceType::Mid => subscribe!(
                        switchboard::get_quotes_topic(instrument_id),
                        SubscribeCommand::Quotes(SubscribeQuotes::new(
                            instrument_id,
                            None,
                            venue,
                            command_id,
                            ts_init,
                            None,
                            None,
                        )),
                        msgbus::subscribe_quotes,
                        msgbus::unsubscribe_quotes,
                        move |quote: &QuoteTick| {
                            if price_type == PriceType::Mid
                                && !(quote.bid_price.is_positive() && quote.ask_price.is_positive())
                            {
                                return None;
                            }
                            let price = quote.extract_price(price_type).ok()?;
                            Some((price, quote.ts_event, quote.ts_init))
                        }
                    ),
                    PriceType::Last => subscribe!(
                        switchboard::get_trades_topic(instrument_id),
                        SubscribeCommand::Trades(SubscribeTrades::new(
                            instrument_id,
                            None,
                            venue,
                            command_id,
                            ts_init,
                            None,
                            None,
                        )),
                        msgbus::subscribe_trades,
                        msgbus::unsubscribe_trades,
                        |trade: &TradeTick| Some((trade.price, trade.ts_event, trade.ts_init))
                    ),
                    PriceType::Mark => subscribe!(
                        switchboard::get_mark_price_topic(instrument_id),
                        SubscribeCommand::MarkPrices(SubscribeMarkPrices::new(
                            instrument_id,
                            None,
                            venue,
                            command_id,
                            ts_init,
                            None,
                            None,
                        )),
                        msgbus::subscribe_mark_prices,
                        msgbus::unsubscribe_mark_prices,
                        |update: &MarkPriceUpdate| Some((
                            update.value,
                            update.ts_event,
                            update.ts_init
                        ))
                    ),
                    PriceType::Index => subscribe!(
                        switchboard::get_index_price_topic(instrument_id),
                        SubscribeCommand::IndexPrices(SubscribeIndexPrices::new(
                            instrument_id,
                            None,
                            venue,
                            command_id,
                            ts_init,
                            None,
                            None,
                        )),
                        msgbus::subscribe_index_prices,
                        msgbus::unsubscribe_index_prices,
                        |update: &IndexPriceUpdate| Some((
                            update.value,
                            update.ts_event,
                            update.ts_init
                        ))
                    ),
                }
            }
            OptionChainReference::Bar { bar_type } => subscribe!(
                switchboard::get_bars_topic(bar_type.standard()),
                SubscribeCommand::Bars(SubscribeBars::new(
                    bar_type,
                    None,
                    Some(bar_type.instrument_id().venue),
                    command_id,
                    ts_init,
                    None,
                    None,
                )),
                msgbus::subscribe_bars,
                msgbus::unsubscribe_bars,
                |bar: &Bar| Some((bar.close, bar.ts_event, bar.ts_init))
            ),
        }
    }

    pub(super) fn accept(&mut self, price: Price, ts_event: UnixNanos, ts_init: UnixNanos) -> bool {
        let timestamp = (ts_event, ts_init);

        if price.is_sentinel()
            || !price.is_positive()
            || self.last_timestamp.is_some_and(|last| timestamp < last)
        {
            return false;
        }

        self.last_timestamp = Some(timestamp);
        true
    }

    pub(super) fn unregister_handler(&mut self) {
        if let Some(unsubscribe) = self.unsubscribe.take() {
            unsubscribe();
        }
    }

    pub(super) fn unsubscribe(mut self, ts_init: UnixNanos) -> Option<UnsubscribeCommand> {
        self.unregister_handler();
        self.command.map(|command| {
            let command_id = command.command_id();
            command.into_unsubscribe(UUID4::new(), ts_init, Some(command_id))
        })
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::types::price::PRICE_UNDEF;
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::zero(Price::from("0"))]
    #[case::negative(Price::from("-1"))]
    #[case::undefined(Price::from_raw(PRICE_UNDEF, 0))]
    fn test_reference_rejects_invalid_prices_without_advancing_time(#[case] invalid: Price) {
        let mut reference = ReferenceSubscription {
            command: None,
            last_timestamp: Some((10.into(), 20.into())),
            unsubscribe: None,
        };

        assert!(!reference.accept(invalid, 12.into(), 22.into()));
        assert_eq!(reference.last_timestamp, Some((10.into(), 20.into())));
        assert!(reference.accept(Price::from("50100"), 11.into(), 21.into()));
        assert_eq!(reference.last_timestamp, Some((11.into(), 21.into())));
    }

    #[rstest]
    fn test_reference_orders_by_event_time_then_init_time() {
        let mut reference = ReferenceSubscription {
            command: None,
            last_timestamp: None,
            unsubscribe: None,
        };

        let price = Price::from("50000");

        assert!(reference.accept(price, 10.into(), 20.into()));
        assert!(!reference.accept(price, 9.into(), 21.into()));
        assert!(!reference.accept(price, 10.into(), 19.into()));
        assert!(reference.accept(price, 10.into(), 20.into()));
        assert!(reference.accept(price, 10.into(), 21.into()));
        assert!(reference.accept(price, 11.into(), 15.into()));
        assert_eq!(reference.last_timestamp, Some((11.into(), 15.into())));
    }
}
