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

use super::*;

#[rstest]
fn test_subscribed_quotes_initially_empty() {
    let (_clock, _cache, emulator) = create_emulator();

    assert!(emulator.borrow().subscribed_quotes().is_empty());
}

#[rstest]
fn test_subscribed_trades_initially_empty() {
    let (_clock, _cache, emulator) = create_emulator();

    assert!(emulator.borrow().subscribed_trades().is_empty());
}

#[rstest]
fn test_get_submit_order_commands_initially_empty() {
    let (_clock, _cache, emulator) = create_emulator();

    assert!(emulator.borrow().get_submit_order_commands().is_empty());
}

#[rstest]
fn test_get_matching_core_returns_none_when_not_created(instrument: CryptoPerpetual) {
    let (_clock, _cache, emulator) = create_emulator();

    assert!(
        emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .is_none()
    );
}

#[rstest]
fn test_on_quote_tick_no_matching_core_does_not_panic(instrument: CryptoPerpetual) {
    let (_clock, _cache, emulator) = create_emulator();
    let quote = create_quote_tick(&instrument, "5060.00", "5070.00");

    emulator.borrow_mut().on_quote_tick(quote);
}

#[rstest]
fn test_on_trade_tick_no_matching_core_does_not_panic(instrument: CryptoPerpetual) {
    let (_clock, _cache, emulator) = create_emulator();
    let trade = create_trade_tick(&instrument, "5065.00");

    emulator.borrow_mut().on_trade_tick(trade);
}

#[rstest]
fn test_submit_order_bid_ask_trigger_creates_matching_core(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    assert!(
        emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .is_some()
    );
}

#[rstest]
fn test_submit_order_bid_ask_trigger_tracks_quote_subscription(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let data_commands = register_data_command_handler("DataEngine.queue_execute.quotes");
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    assert_eq!(emulator.borrow().subscribed_quotes(), vec![instrument.id()]);
    assert!(emulator.borrow().subscribed_trades().is_empty());

    let commands = data_commands.get_messages();
    assert_eq!(commands.len(), 1);
    assert!(matches!(
        &commands[0],
        DataCommand::Subscribe(SubscribeCommand::Quotes(command))
            if command.instrument_ids == [instrument.id()]
    ));

    let quote = create_quote_tick(&instrument, "5060.00", "5070.00");
    msgbus::publish_quote(get_quotes_topic(instrument.id()), &quote);
    let core = emulator
        .borrow()
        .get_matching_core(&instrument.id())
        .unwrap();
    assert_eq!(core.bid, Some(Price::from("5060.00")));
    assert_eq!(core.ask, Some(Price::from("5070.00")));
}

#[rstest]
fn test_submit_order_last_price_trigger_tracks_trade_subscription(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let data_commands = register_data_command_handler("DataEngine.queue_execute.trades");
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::LastPrice);
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    assert!(emulator.borrow().subscribed_quotes().is_empty());
    assert_eq!(emulator.borrow().subscribed_trades(), vec![instrument.id()]);

    let commands = data_commands.get_messages();
    assert_eq!(commands.len(), 1);
    assert!(matches!(
        &commands[0],
        DataCommand::Subscribe(SubscribeCommand::Trades(command))
            if command.instrument_ids == [instrument.id()]
    ));

    let trade = create_trade_tick(&instrument, "5065.00");
    msgbus::publish_trade(get_trades_topic(instrument.id()), &trade);
    let core = emulator
        .borrow()
        .get_matching_core(&instrument.id())
        .unwrap();
    assert_eq!(core.last, Some(Price::from("5065.00")));
}

#[rstest]
#[case(TriggerType::Default)]
#[case(TriggerType::BidAsk)]
#[case(TriggerType::LastPrice)]
fn test_subscriptions_retry_after_handler_registration_without_duplicates(
    instrument: CryptoPerpetual,
    #[case] emulation_trigger: TriggerType,
) {
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
    let data_commands = register_data_command_handler("DataEngine.queue_execute.retry");
    add_instrument_to_cache(&cache, &instrument);

    for i in 0..3 {
        if i == 1 {
            OrderEmulator::register_msgbus_handlers(&emulator);
        }

        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(format!("O-SUBSCRIBE-{i}")))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(emulation_trigger)
            .build();
        submit_to_emulator(&cache, &emulator, &instrument, &order);

        let expected = if i == 0 {
            Vec::new()
        } else {
            vec![instrument.id()]
        };

        let emulator = emulator.borrow();

        if emulation_trigger == TriggerType::LastPrice {
            assert_eq!(emulator.subscribed_trades(), expected);
            assert_eq!(emulator.subscribed_quotes(), Vec::new());
        } else {
            assert_eq!(emulator.subscribed_quotes(), expected);
            assert_eq!(emulator.subscribed_trades(), Vec::new());
        }

        assert_eq!(data_commands.get_messages().len(), usize::from(i != 0));
    }

    let quote = create_quote_tick(&instrument, "5000.00", "5001.00");
    let trade = create_trade_tick(&instrument, "4999.00");
    msgbus::publish_quote(get_quotes_topic(instrument.id()), &quote);
    msgbus::publish_trade(get_trades_topic(instrument.id()), &trade);
    let core = emulator
        .borrow()
        .get_matching_core(&instrument.id())
        .unwrap();

    if emulation_trigger == TriggerType::LastPrice {
        assert_eq!(core.bid, None);
        assert_eq!(core.ask, None);
        assert_eq!(core.last, Some(trade.price));
    } else {
        assert_eq!(core.bid, Some(quote.bid_price));
        assert_eq!(core.ask, Some(quote.ask_price));
        assert_eq!(core.last, None);
    }
}

#[rstest]
fn test_reset_unsubscribes_in_sorted_instrument_order(
    instrument: CryptoPerpetual,
    #[values(TriggerType::BidAsk, TriggerType::LastPrice)] emulation_trigger: TriggerType,
) {
    let (_clock, cache, emulator) = create_emulator();
    let data_commands = register_data_command_handler("DataEngine.queue_execute.reset_order");

    // Registered in an order that is neither sorted nor reverse sorted, and five
    // entries leave a 1-in-120 chance that AHash order coincides with the expectation.
    let ids = [
        "SOLUSDT-PERP.BINANCE",
        "ADAUSDT-PERP.BINANCE",
        "XRPUSDT-PERP.BINANCE",
        "BTCUSDT-PERP.BINANCE",
        "DOTUSDT-PERP.BINANCE",
    ];

    for (i, id) in ids.iter().enumerate() {
        let mut variant = instrument.clone();
        variant.id = InstrumentId::from(*id);
        add_instrument_to_cache(&cache, &variant);

        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(variant.id)
            .client_order_id(ClientOrderId::from(format!("O-RESET-{i}").as_str()))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(emulation_trigger)
            .build();
        let command = create_submit_order(&variant, &order);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);
    }

    data_commands.clear();

    emulator.borrow_mut().reset();

    let unsubscribed: Vec<InstrumentId> = data_commands
        .get_messages()
        .iter()
        .filter_map(|command| match command {
            DataCommand::Unsubscribe(UnsubscribeCommand::Quotes(command))
                if emulation_trigger == TriggerType::BidAsk =>
            {
                Some(command.single_instrument_id().unwrap())
            }
            DataCommand::Unsubscribe(UnsubscribeCommand::Trades(command))
                if emulation_trigger == TriggerType::LastPrice =>
            {
                Some(command.single_instrument_id().unwrap())
            }
            _ => None,
        })
        .collect();

    let mut expected: Vec<InstrumentId> = ids.iter().map(|id| InstrumentId::from(*id)).collect();
    expected.sort();

    assert_eq!(unsubscribed, expected);
}
