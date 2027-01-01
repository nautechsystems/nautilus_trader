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

#![no_main]

use nautilus_kalshi::{
    common::parse::{parse_instrument_id, parse_ticker},
    data::{quote, trade},
    websocket::{messages::KalshiWsMessage, parse::decode_frame},
};
use nautilus_live::fuzz::fuzz_target;
use nautilus_model::instruments::BinaryOption;
use rust_decimal::Decimal;

#[path = "../common/mod.rs"]
mod common;

fuzz_target!(|data: &[u8]| {
    let Some(data) = common::capped(data) else {
        return;
    };
    let instrument = common::instrument(None);
    probe(&instrument, data);
    if let Ok(text) = std::str::from_utf8(data) {
        probe_text(&instrument, text);
    }
});

fn probe(instrument: &BinaryOption, data: &[u8]) {
    let first = decode_frame(data);
    let second = decode_frame(data);
    assert_eq!(first.is_ok(), second.is_ok(), "frame rejection changed");

    let Ok(message) = first else {
        return;
    };

    assert_eq!(message, second.unwrap(), "decoded frame changed");
    assert_domain(instrument, &message);
}

fn probe_text(instrument: &BinaryOption, text: &str) {
    probe(instrument, text.as_bytes());

    for kind in ["ticker", "trade", "orderbook_snapshot", "orderbook_delta"] {
        let frame = format!(r#"{{"type":"{kind}","sid":1,"seq":1,"msg":{text}}}"#);
        probe(instrument, frame.as_bytes());
    }
}

fn assert_domain(instrument: &BinaryOption, message: &KalshiWsMessage) {
    match message {
        KalshiWsMessage::Ticker(data) => {
            if let Ok(Some(tick)) = quote(
                data.msg.clone(),
                instrument,
                nautilus_core::UnixNanos::from(1),
            ) {
                assert_price(tick.bid_price.as_decimal());
                assert_price(tick.ask_price.as_decimal());
                assert!(tick.bid_price <= tick.ask_price, "decoded quote is crossed");
                assert!(tick.bid_size.is_positive() && tick.ask_size.is_positive());
            }
        }
        KalshiWsMessage::Trade(data) => {
            if let Ok(Some(tick)) = trade(
                data.msg.clone(),
                instrument,
                nautilus_core::UnixNanos::from(1),
            ) {
                assert_price(tick.price.as_decimal());
                assert!(
                    tick.size.is_positive(),
                    "decoded trade size is not positive"
                );
            }
        }
        other => {
            if let Some((_, data)) = other.data()
                && let Some(ticker) = data.msg.get("market_ticker").and_then(|v| v.as_str())
                && let Ok(id) = parse_instrument_id(ticker)
            {
                assert_eq!(parse_ticker(id).unwrap(), ticker);
            }
        }
    }
}

fn assert_price(price: Decimal) {
    assert!(
        price >= Decimal::ZERO && price <= Decimal::ONE,
        "decoded price left the binary payout interval"
    );
}
