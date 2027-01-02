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

//! Checked conversion from FinFeed WebSocket frames into Nautilus market data ticks.

use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{QuoteTick, TradeTick},
    enums::AggressorSide,
    identifiers::TradeId,
    instruments::BinaryOption,
};

use super::messages::{WsQuote, WsTrade};
use crate::{common::symbol::venue_exchange, http::models::TradeSide, parse};

fn check_identity(
    exchange_id: &str,
    market_id: &str,
    instrument: &BinaryOption,
    label: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        venue_exchange(&instrument.id) == Some(exchange_id)
            && instrument.id.symbol.as_str() == market_id,
        "FinFeed WebSocket {label} identity mismatch"
    );
    Ok(())
}

pub(crate) fn ws_quote(
    source: &WsQuote,
    instrument: &BinaryOption,
    ts_init: UnixNanos,
) -> anyhow::Result<QuoteTick> {
    check_identity(
        source.exchange_id.as_str(),
        source.market_id.as_str(),
        instrument,
        "quote",
    )?;

    let bid = parse::price(source.bid, instrument)?;
    let ask = parse::price(source.ask, instrument)?;
    let bid_qty = parse::qty(source.bid_size, instrument)?;
    let ask_qty = parse::qty(source.ask_size, instrument)?;
    if !bid_qty.is_zero() && !ask_qty.is_zero() {
        anyhow::ensure!(
            bid <= ask,
            "crossed FinFeed quote: bid {bid} exceeds ask {ask}"
        );
    }

    let ts_event = parse::timestamp(source.timestamp)?;
    QuoteTick::new_checked(instrument.id, bid, ask, bid_qty, ask_qty, ts_event, ts_init)
}

pub(crate) fn ws_trade(
    source: &WsTrade,
    instrument: &BinaryOption,
    ts_init: UnixNanos,
) -> anyhow::Result<TradeTick> {
    check_identity(
        source.exchange_id.as_str(),
        source.market_id.as_str(),
        instrument,
        "trade",
    )?;

    if let Some(outcome) = &source.outcome {
        anyhow::ensure!(
            instrument
                .outcome
                .as_ref()
                .is_some_and(|expected| expected.as_str() == outcome),
            "FinFeed trade outcome mismatch"
        );
    }

    let trade_id = TradeId::new_checked(&source.id)?;
    let value = parse::price(source.price, instrument)?;
    let size = parse::qty(source.quantity, instrument)?;
    let ts_event = parse::timestamp(source.timestamp)?;

    if source.side == Some(TradeSide::Other) {
        log::warn!(
            "Unknown FinFeed trade side for {}, no aggressor-side inference",
            instrument.id
        );
    }

    TradeTick::new_checked(
        instrument.id,
        value,
        size,
        AggressorSide::NoAggressor,
        trade_id,
        ts_event,
        ts_init,
    )
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::identifiers::InstrumentId;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;
    use crate::http::{models::Market, parse::parse_instrument};

    fn polymarket_instrument() -> BinaryOption {
        let market: Market =
            serde_json::from_str(include_str!("../../test_data/polymarket-market.json")).unwrap();
        parse_instrument(&market, UnixNanos::default()).unwrap()
    }

    #[rstest]
    #[case("0.30", "0.40", "10", "20", true)]
    #[case("0.40", "0.40", "10", "20", true)]
    #[case("0.41", "0.40", "10", "20", false)]
    #[case("0.64", "0", "10", "0", true)]
    #[case("0", "0.36", "0", "20", true)]
    #[case("0", "0", "0", "0", true)]
    fn ws_quote_allows_one_sided_zeros_and_rejects_crossed_two_sided(
        #[case] bid: &str,
        #[case] ask: &str,
        #[case] bid_size: &str,
        #[case] ask_size: &str,
        #[case] valid: bool,
    ) {
        let instrument = polymarket_instrument();

        let source = WsQuote {
            exchange_id: Ustr::from("POLYMARKET"),
            market_id: Ustr::from("TEST-OUTCOME_NO"),
            bid: Decimal::from_str_exact(bid).unwrap(),
            ask: Decimal::from_str_exact(ask).unwrap(),
            bid_size: Decimal::from_str_exact(bid_size).unwrap(),
            ask_size: Decimal::from_str_exact(ask_size).unwrap(),
            timestamp: "2026-06-23T12:34:56.7890000Z".parse().unwrap(),
            time_received: Some("2026-06-23T12:34:56.8010000Z".parse().unwrap()),
        };

        let ts_init = UnixNanos::from(1_800_000_000_000_000_123);
        let result = ws_quote(&source, &instrument, ts_init);
        if valid {
            let tick = result.unwrap();
            assert_eq!(tick.instrument_id, instrument.id);
            assert_eq!(tick.bid_price.as_decimal(), source.bid);
            assert_eq!(tick.ask_price.as_decimal(), source.ask);
            assert_eq!(tick.bid_size.as_decimal(), source.bid_size);
            assert_eq!(tick.ask_size.as_decimal(), source.ask_size);
            assert_eq!(tick.ts_init, ts_init);
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "crossed FinFeed quote: bid 0.4100 exceeds ask 0.4000"
            );
        }
    }

    #[rstest]
    fn ws_trade_converts_exact_fields_and_uses_adapter_ts_init() {
        let instrument = polymarket_instrument();

        let source = WsTrade {
            exchange_id: Ustr::from("POLYMARKET"),
            market_id: Ustr::from("TEST-OUTCOME_NO"),
            id: "ws-trade-1".to_owned(),
            price: Decimal::from_str_exact("0.65").unwrap(),
            quantity: Decimal::from_str_exact("12.5").unwrap(),
            side: Some(TradeSide::Sell),
            outcome: Some("No".to_owned()),
            timestamp: "2026-06-23T12:34:56.7890000Z".parse().unwrap(),
            time_finfeed: None,
        };

        let ts_init = UnixNanos::from(1_800_000_000_000_000_456);
        let tick = ws_trade(&source, &instrument, ts_init).unwrap();
        assert_eq!(
            tick.instrument_id,
            InstrumentId::from("TEST-OUTCOME_NO.FINFEED_POLYMARKET")
        );
        assert_eq!(
            tick.price.as_decimal(),
            Decimal::from_str_exact("0.65").unwrap()
        );
        assert_eq!(
            tick.size.as_decimal(),
            Decimal::from_str_exact("12.5").unwrap()
        );
        assert_eq!(tick.aggressor_side, AggressorSide::NoAggressor);
        assert_eq!(tick.trade_id.as_str(), "ws-trade-1");
        assert_eq!(tick.ts_init, ts_init);
    }

    #[rstest]
    fn ws_quote_and_trade_reject_identity_and_outcome_mismatch() {
        let instrument = polymarket_instrument();
        let ts_init = UnixNanos::from(1_800_000_000_000_000_789);

        let quote = WsQuote {
            exchange_id: Ustr::from("KALSHI"),
            market_id: Ustr::from("TEST-OUTCOME_NO"),
            bid: Decimal::from_str_exact("0.3").unwrap(),
            ask: Decimal::from_str_exact("0.4").unwrap(),
            bid_size: Decimal::from_str_exact("1").unwrap(),
            ask_size: Decimal::from_str_exact("1").unwrap(),
            timestamp: "2026-06-23T12:34:56Z".parse().unwrap(),
            time_received: None,
        };

        assert_eq!(
            ws_quote(&quote, &instrument, ts_init)
                .unwrap_err()
                .to_string(),
            "FinFeed WebSocket quote identity mismatch"
        );

        let trade = WsTrade {
            exchange_id: Ustr::from("POLYMARKET"),
            market_id: Ustr::from("TEST-OUTCOME_NO"),
            id: "ws-trade-2".to_owned(),
            price: Decimal::from_str_exact("0.3").unwrap(),
            quantity: Decimal::from_str_exact("1").unwrap(),
            side: None,
            outcome: Some("Yes".to_owned()),
            timestamp: "2026-06-23T12:34:56Z".parse().unwrap(),
            time_finfeed: None,
        };

        assert_eq!(
            ws_trade(&trade, &instrument, ts_init)
                .unwrap_err()
                .to_string(),
            "FinFeed trade outcome mismatch"
        );
    }
}
