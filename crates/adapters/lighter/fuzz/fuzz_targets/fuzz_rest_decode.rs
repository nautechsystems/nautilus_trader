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

//! Fuzz Lighter REST payload deserialization and domain instrument/market-data parsing.

use ahash::AHashSet;
use nautilus_lighter::{
    common::{
        enums::{LighterCandleResolution, LighterMarketStatus, LighterTradeType},
        parse::funding_rate_from_percent,
        symbol::{MarketRegistry, binary_option_market_id_from_instrument_id},
    },
    config::LighterBinaryOptionsConfig,
    http::{
        models::{
            LighterAccountsResponse, LighterCandles, LighterEvents, LighterFundingDirection,
            LighterFundings, LighterOrderBookDetails, LighterOrderBookOrders, LighterOrderBooks,
            LighterOrders, LighterResultCode, LighterSendTxBatchResponse, LighterSendTxResponse,
            LighterTrades, LighterTx,
        },
        parse::{
            parse_binary_option_events_instruments_with_status, parse_candle_bar,
            parse_funding_rate_update, parse_l2_order_book_snapshot,
            parse_order_book_details_instruments_with_status, parse_order_book_snapshot,
            parse_trade_tick, register_order_books,
        },
    },
};
use nautilus_live::fuzz::fuzz_target;
use nautilus_model::{
    data::BarType,
    enums::{AggregationSource, BookAction, RecordFlag},
    instruments::{Instrument, InstrumentAny},
};
use rust_decimal::Decimal;

#[path = "../common/mod.rs"]
mod common;

fn check_binary_option_events(events: &LighterEvents) {
    let registry = MarketRegistry::new();
    let parsed = parse_binary_option_events_instruments_with_status(
        &registry,
        &events.events,
        None,
        common::TS_INIT,
    );

    if let Ok(items) = parsed {
        let mut seen_ids = AHashSet::with_capacity(items.len());

        for (instrument, status) in &items {
            let InstrumentAny::BinaryOption(bo) = instrument else {
                panic!("binary option event parser emitted non-BinaryOption instrument");
            };

            assert!(
                seen_ids.insert(bo.id),
                "duplicate binary option instrument_id {}",
                bo.id,
            );
            assert_eq!(bo.margin_init, Decimal::ZERO);
            assert_eq!(bo.margin_maint, Decimal::ZERO);

            let market_id = binary_option_market_id_from_instrument_id(&bo.id)
                .expect("parsed binary option instrument_id must encode market_id");
            assert_eq!(registry.market_index(&bo.id), Some(market_id));
            assert_eq!(registry.instrument_id(market_id), Some(bo.id));

            if *status != LighterMarketStatus::Settled
                && let Some(info) = bo.info.as_ref()
            {
                assert!(
                    info.get("outcome").is_none(),
                    "non-settled binary option must not expose info[\"outcome\"]",
                );
                assert!(
                    info.get("settlement_price").is_none(),
                    "non-settled binary option must not expose info[\"settlement_price\"]",
                );
            }
        }
    }

    if let Some(first_event) = events.events.first()
        && let Ok(creator) = u64::try_from(first_event.creator_account_index)
    {
        let filter = LighterBinaryOptionsConfig::builder()
            .creator_account_index(creator)
            .active(None)
            .build();
        let filtered_registry = MarketRegistry::new();
        let _ = parse_binary_option_events_instruments_with_status(
            &filtered_registry,
            &events.events,
            Some(&filter),
            common::TS_INIT,
        );
    }
}

fn check_order_book_details(details: &LighterOrderBookDetails) {
    let registry = MarketRegistry::new();
    let parsed = parse_order_book_details_instruments_with_status(
        &registry,
        &details.order_book_details,
        &details.spot_order_book_details,
        common::TS_INIT,
    );

    if parsed.is_ok() {
        for market_index in registry.all_market_indices() {
            let id = registry
                .instrument_id(market_index)
                .expect("registered market_index must resolve to an instrument_id");
            assert_eq!(registry.market_index(&id), Some(market_index));
        }
    }
}

fn check_order_book_orders(snapshot: &LighterOrderBookOrders) {
    let fixtures = common::fixture_instruments();
    let instrument = &fixtures.perp;
    let id = instrument.id();
    let price_precision = instrument.price_precision();
    let size_precision = instrument.size_precision();

    if let Ok(deltas) = parse_order_book_snapshot(
        snapshot,
        id,
        price_precision,
        size_precision,
        common::TS_INIT,
        common::TS_INIT,
    ) {
        let expected_len = snapshot.bids.len() + snapshot.asks.len() + 1;
        assert_eq!(deltas.instrument_id, id);
        assert_eq!(deltas.deltas.len(), expected_len);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);

        let last_idx = deltas.deltas.len() - 1;
        for (idx, delta) in deltas.deltas.iter().enumerate() {
            let expected_flags = if idx == last_idx {
                RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
            } else {
                RecordFlag::F_SNAPSHOT as u8
            };

            assert_eq!(delta.flags, expected_flags);
        }
    }

    let book = parse_l2_order_book_snapshot(snapshot, id, price_precision, size_precision);
    assert_eq!(book.instrument_id, id);
}

fuzz_target!(|data: &[u8]| {
    let Some(data) = common::capped(data) else {
        return;
    };

    let fixtures = common::fixture_instruments();

    if let Ok(events) = serde_json::from_slice::<LighterEvents>(data) {
        check_binary_option_events(&events);
    }

    if let Ok(details) = serde_json::from_slice::<LighterOrderBookDetails>(data) {
        check_order_book_details(&details);
    }

    if let Ok(order_books) = serde_json::from_slice::<LighterOrderBooks>(data) {
        let registry = MarketRegistry::new();
        register_order_books(&registry, &order_books.order_books);
    }

    if let Ok(snapshot) = serde_json::from_slice::<LighterOrderBookOrders>(data) {
        check_order_book_orders(&snapshot);
    }

    if let Ok(trades) = serde_json::from_slice::<LighterTrades>(data) {
        for trade in &trades.trades {
            for instrument in common::all_instruments() {
                let result = parse_trade_tick(trade, instrument, common::TS_INIT);
                if trade.trade_type == LighterTradeType::MarketSettlement {
                    assert!(
                        result.is_err(),
                        "market-settlement row must not parse as TradeTick",
                    );
                }
            }
        }
    }

    if let Ok(candles) = serde_json::from_slice::<LighterCandles>(data) {
        let bar_spec = LighterCandleResolution::OneMinute.to_bar_spec();
        let bar_type = BarType::new(fixtures.perp.id(), bar_spec, AggregationSource::External);
        for candle in &candles.candles {
            let has_invalid_wire_value = candle.open <= Decimal::ZERO
                || candle.high <= Decimal::ZERO
                || candle.low <= Decimal::ZERO
                || candle.close <= Decimal::ZERO
                || candle.volume_base.is_sign_negative();
            let result = parse_candle_bar(candle, bar_type, &fixtures.perp, common::TS_INIT);

            if has_invalid_wire_value {
                assert!(
                    result.is_err(),
                    "non-positive candle OHLC or negative volume must fail"
                );
            } else if let Ok(bar) = result {
                assert!(bar.open.as_decimal() >= Decimal::ZERO);
                common::assert_bar_ohlc(&bar);
            }
        }
    }

    if let Ok(fundings) = serde_json::from_slice::<LighterFundings>(data) {
        let perp_id = fixtures.perp.id();

        for funding in &fundings.fundings {
            if let Ok(update) =
                parse_funding_rate_update(funding, perp_id, Some(60), common::TS_INIT)
            {
                let magnitude = funding_rate_from_percent(funding.rate);
                let expected = match funding.direction {
                    LighterFundingDirection::Long => magnitude,
                    LighterFundingDirection::Short => -magnitude,
                };
                assert_eq!(update.rate, expected);

                if funding.rate > Decimal::ZERO {
                    match funding.direction {
                        LighterFundingDirection::Long => assert!(update.rate >= Decimal::ZERO),
                        LighterFundingDirection::Short => assert!(update.rate <= Decimal::ZERO),
                    }
                }
            }
        }
    }

    if let Ok(orders) = serde_json::from_slice::<LighterOrders>(data) {
        orders.orders.iter().for_each(common::check_order_report);
    }
    let _ = serde_json::from_slice::<LighterAccountsResponse>(data);
    let _ = serde_json::from_slice::<LighterTx>(data);
    let _ = serde_json::from_slice::<LighterResultCode>(data);
    let _ = serde_json::from_slice::<LighterSendTxResponse>(data);
    let _ = serde_json::from_slice::<LighterSendTxBatchResponse>(data);
});
