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

use std::{cell::RefCell, process::Command, rc::Rc};

use nautilus_backtest::data_client::BacktestDataClient;
use nautilus_common::{
    cache::Cache,
    clients::DataClient,
    clock::{Clock, VirtualClock},
    messages::data::{
        DataCommand, RequestInstruments, RequestOptionChainReferencePrice, SubscribeBars,
        SubscribeCommand, SubscribeOptionChain, UnsubscribeBars,
    },
    msgbus::MessageBus,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::{client::DataClientAdapter, engine::DataEngine};
use nautilus_model::{
    data::{BarType, option_chain::StrikeRange},
    enums::OptionKind,
    identifiers::{ClientId, InstrumentId, OptionSeriesId, Symbol, TraderId, Venue},
    instruments::{CryptoOption, InstrumentAny},
    stubs::TestDefault,
    types::{Currency, Money, Price, Quantity},
};
use rstest::rstest;
use ustr::Ustr;

use crate::start_log_capture;

const EXPIRATION_NS: u64 = 1_704_067_200_000_000_000;

fn make_btc_option(strike: &str, kind: OptionKind) -> InstrumentAny {
    let kind_char = match kind {
        OptionKind::Call => "C",
        OptionKind::Put => "P",
    };
    let symbol_str = format!("BTC-20240101-{strike}-{kind_char}.DERIBIT");
    let raw_symbol_str = symbol_str.split('.').next().unwrap();
    InstrumentAny::CryptoOption(
        CryptoOption::builder()
            .instrument_id(InstrumentId::from(symbol_str.as_str()))
            .raw_symbol(Symbol::from(raw_symbol_str))
            .underlying(Currency::from("BTC"))
            .quote_currency(Currency::USD())
            .strike_currency(Currency::USD())
            .settlement_currency(Currency::from("BTC"))
            .is_inverse(false)
            .option_kind(kind)
            .strike_price(Price::from(strike))
            .activation_ns(UnixNanos::from(1_671_696_000_000_000_000_u64))
            .expiration_ns(UnixNanos::from(EXPIRATION_NS))
            .price_precision(3)
            .size_precision(1)
            .price_increment(Price::from("0.001"))
            .size_increment(Quantity::from("0.1"))
            .multiplier(Quantity::from(1))
            .lot_size(Quantity::from(1))
            .max_quantity(Quantity::from("9000.0"))
            .min_quantity(Quantity::from("0.1"))
            .min_notional(Money::new(10.00, Currency::USD()))
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap(),
    )
}

#[rstest]
fn test_bar_list_hooks_accept_every_full_type() {
    let venue = Venue::from("SIM");

    let mut client = BacktestDataClient::new(
        ClientId::from("SIM"),
        venue,
        Rc::new(RefCell::new(Cache::default())),
    );

    let command = SubscribeBars::new(
        [
            BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL"),
            BarType::from("AUD/USD.SIM-5-MINUTE-LAST-EXTERNAL"),
        ],
        Some(client.client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::from(17),
        Some(UUID4::new()),
        None,
    );

    let unsubscribe = UnsubscribeBars::new(
        command.bar_types.clone(),
        command.client_id,
        command.venue,
        UUID4::new(),
        UnixNanos::from(23),
        command.correlation_id,
        command.params.clone(),
    );

    assert!(client.subscribe_bars(command).is_ok());
    assert!(client.unsubscribe_bars(&unsubscribe).is_ok());
}

#[rstest]
fn test_request_instruments_returns_unsupported_error() {
    const CHILD: &str = "NAUTILUS_TEST_DATA_CLIENT_REQUEST_INSTRUMENTS_CHILD";

    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "data_client::test_request_instruments_returns_unsupported_error",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let log_capture = start_log_capture();

    let client_id = ClientId::new("BACKTEST");
    let venue = Venue::new("BACKTEST");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let client = BacktestDataClient::new(client_id, venue, cache);

    let request = RequestInstruments::new(
        None,
        None,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let result = client.request_instruments(request);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Data client BACKTEST does not support RequestInstruments"
    );
    assert!(log_capture.messages().is_empty());
}

#[rstest]
fn test_option_chain_reference_price_is_unsupported() {
    let client_id = ClientId::new("BACKTEST");
    let venue = Venue::new("BACKTEST");
    let cache = Rc::new(RefCell::new(Cache::default()));
    let client = BacktestDataClient::new(client_id, venue, cache);
    let series_id = OptionSeriesId::new_derived(
        venue,
        Ustr::from("BTC"),
        Ustr::from("BTC"),
        UnixNanos::default(),
    );

    let request = RequestOptionChainReferencePrice::new(
        series_id,
        InstrumentId::from("BTC-TEST-50000-C.BACKTEST"),
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let result = client.request_option_chain_reference_price(request);
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("backtest data client"));
}

#[rstest]
fn test_atm_relative_subscription_unblocks_via_backtest_client() {
    let _ =
        MessageBus::new(TraderId::test_default(), UUID4::new(), None, None).register_message_bus();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let data_engine = Rc::new(RefCell::new(DataEngine::new(
        clock.clone(),
        cache.clone(),
        None,
    )));
    DataEngine::register_msgbus_handlers(&data_engine);

    let client_id = ClientId::new("DERIBIT");
    let venue = Venue::new("DERIBIT");
    let backtest_client = BacktestDataClient::new(client_id, venue, cache.clone());
    let adapter = DataClientAdapter::new(
        client_id,
        Some(venue),
        true,
        true,
        Box::new(backtest_client),
    );
    data_engine
        .borrow_mut()
        .register_client(adapter, Some(venue));

    for strike in &["45000.000", "50000.000", "55000.000"] {
        let _ = cache
            .borrow_mut()
            .add_instrument(make_btc_option(strike, OptionKind::Call));
        let _ = cache
            .borrow_mut()
            .add_instrument(make_btc_option(strike, OptionKind::Put));
    }

    let series_id = OptionSeriesId::new_derived(
        venue,
        Ustr::from("BTC"),
        Ustr::from("BTC"),
        UnixNanos::from(EXPIRATION_NS),
    );

    let cmd = DataCommand::Subscribe(SubscribeCommand::OptionChain(
        SubscribeOptionChain::new(
            series_id,
            StrikeRange::AtmRelative {
                strikes_above: 2,
                strikes_below: 2,
            },
            Some(1000),
            UUID4::new(),
            UnixNanos::default(),
            Some(client_id),
            Some(venue),
            None,
        )
        .unwrap(),
    ));

    data_engine.borrow_mut().execute(cmd);

    // The backtest client returns Err for the reference-price request. The engine fallback
    // synchronously removes the pending request and creates the manager without response routing.
    let engine = data_engine.borrow();
    assert_eq!(engine.pending_option_chain_request_count(), 0);
    assert!(engine.has_option_chain_manager(&series_id));
    assert!(
        !clock
            .borrow()
            .timer_names()
            .contains(&"option-chain-reference-price-timeout")
    );
}
