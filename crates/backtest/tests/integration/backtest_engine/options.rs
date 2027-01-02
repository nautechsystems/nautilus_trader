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

use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
};
use nautilus_common::{actor::DataActor, greeks::GreeksCalculator};
use nautilus_core::{DurationNanos, UnixNanos};
use nautilus_execution::{
    engine::stubs::StubExecutionClient,
    models::{
        fee::{FeeModelAny, FixedFeeModel, MakerTakerFeeModel},
        latency::{LatencyModelHandle, StaticLatencyModel},
    },
};
use nautilus_model::{
    accounts::AccountAny,
    data::{
        Bar, BarSpecification, BarType, Data, HasTsInit, IndexPriceUpdate, InstrumentClose,
        TradeTick,
    },
    enums::{
        AccountType, AggregationSource, BarAggregation, BookType, ExerciseStyle,
        InstrumentCloseType, LiquiditySide, OmsType, OptionPremiumStyle, OrderSide, OrderType,
        PositionSide, PriceType, SettlementType,
    },
    events::{OrderEventAny, OrderFilled},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, Symbol, Venue,
    },
    instruments::{
        IndexInstrument, Instrument, InstrumentAny,
        stubs::{crypto_option_btc_deribit, futures_contract_es},
    },
    orders::Order,
    position::Position,
    types::{Currency, ERROR_PRICE, Money, Price, Quantity},
};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;

use super::*;

#[rstest]
fn test_instrument_close_precedes_expiration_timer_at_same_timestamp(
    #[values(false, true)] quote_at_expiration: bool,
    #[values(false, true)] invalid_expiry_price: bool,
) {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let underlying = option_underlying_equity(venue);
    let option = option_contract(venue, expiration_ns);
    let underlying_id = underlying.id();
    let option_id = option.id();

    let close_price = if invalid_expiry_price {
        ERROR_PRICE
    } else {
        Price::from("7.25")
    };

    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let venue_config = SimulatedVenueConfig::builder()
        .venue(venue)
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L1_MBP)
        .starting_balances(vec![Money::from("1_000_000 USD")])
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();
    engine.add_venue(venue_config).unwrap();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option).unwrap();
    engine
        .add_strategy(OpenOptionOnQuote::new(option_id, Quantity::from(1)))
        .unwrap();

    // Out of the money, so the close fills at `close_price` and a timer-first expiry at zero
    let mut data = vec![
        quote_with_size(
            option_id,
            "5.00",
            "5.10",
            "1",
            expiration_ns.as_u64() - 2_000,
        ),
        trade(
            underlying_id,
            "140.00",
            "100",
            expiration_ns.as_u64() - 1_000,
        ),
        Data::InstrumentClose(InstrumentClose::new(
            option_id,
            close_price,
            InstrumentCloseType::ContractExpired,
            expiration_ns,
            expiration_ns,
        )),
    ];

    if quote_at_expiration {
        data.insert(
            2,
            quote_with_size(option_id, "5.00", "5.10", "1", expiration_ns.as_u64()),
        );
    }

    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(
            Some(UnixNanos::from(expiration_ns.as_u64() - 3_000)),
            Some(expiration_ns),
            None,
            false,
        )
        .unwrap();

    if invalid_expiry_price {
        let cache = engine.kernel().cache.borrow();
        let positions = cache.positions_open(None, Some(&option_id), None, None, None);

        let [position] = positions.as_slice() else {
            panic!("expected the option to remain open after rejecting its expiry price");
        };

        assert_eq!(position.quantity, Quantity::from(1));
        assert_eq!(
            account_total(&engine, "OPRA", Currency::USD()),
            Some(Money::from("999490 USD"))
        );
        return;
    }

    assert_eq!(
        expiration_fill_price(&engine, venue, option_id),
        close_price
    );
}

#[derive(Debug)]
struct TradePriceStrategy {
    core: StrategyCore,
    instrument_ids: [InstrumentId; 2],
    received: Rc<RefCell<Vec<TradeTick>>>,
}

nautilus_strategy!(TradePriceStrategy);

impl DataActor for TradePriceStrategy {
    fn on_start(&mut self) -> anyhow::Result<()> {
        for instrument_id in self.instrument_ids {
            self.subscribe_trades(instrument_id, None, None);
        }

        Ok(())
    }

    fn on_trade(&mut self, tick: &TradeTick) -> anyhow::Result<()> {
        let last = self.cache().price(&tick.instrument_id, PriceType::Last);
        anyhow::ensure!(
            last == Some(tick.price),
            "Cached LAST for {} was {last:?}, expected {}",
            tick.instrument_id,
            tick.price,
        );
        self.received.borrow_mut().push(*tick);
        Ok(())
    }
}

#[rstest]
fn test_synthetic_bar_trades_replay_to_strategy_and_greeks() {
    let venue = Venue::from("BINANCE");
    let now = UnixNanos::from(1_700_000_000_000_000_000_u64);
    let expiry = now + DurationNanos::from_secs(30 * 24 * 60 * 60);
    let underlying = option_underlying_equity(venue);
    let option = option_contract(venue, expiry);
    let underlying_id = underlying.id();
    let option_id = option.id();
    let mut engine = create_engine();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option).unwrap();

    let received = Rc::new(RefCell::new(Vec::new()));
    engine
        .add_strategy(TradePriceStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            instrument_ids: [underlying_id, option_id],
            received: received.clone(),
        })
        .unwrap();

    let mut expected = Vec::new();
    let spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);

    for (instrument, prices, volume, ts_init) in [
        (
            &underlying,
            ["149.50", "150.50", "149.00", "150.00"],
            "7",
            now - DurationNanos::new(1),
        ),
        (&option, ["8.00", "8.75", "7.65", "8.25"], "2", now),
    ] {
        let instrument_id = instrument.id();
        let bar_type = BarType::new(instrument_id, spec, AggregationSource::External);
        let [open, high, low, close] = prices.map(Price::from);
        let ts_event = ts_init - DurationNanos::from_secs(60);

        let bar = Bar::new(
            bar_type,
            open,
            high,
            low,
            close,
            Quantity::from(volume),
            ts_event,
            ts_init,
        );

        let ticks = bar.to_trade_ticks(instrument.size_increment()).unwrap();
        let data = ticks.iter().copied().map(Data::Trade).collect();
        engine.add_data(data, None, true, true).unwrap();
        expected.extend(ticks);
    }

    engine.run(None, None, None, false).unwrap();

    assert_eq!(*received.borrow(), expected);
    assert_eq!(engine.get_result().iterations, 6);
    let cache = &engine.kernel().cache;

    {
        let cache = cache.borrow();
        assert_eq!(
            cache.price(&underlying_id, PriceType::Last),
            Some(Price::from("150.00"))
        );
        assert_eq!(
            cache.price(&option_id, PriceType::Last),
            Some(Price::from("8.25"))
        );
        assert_eq!(cache.price(&underlying_id, PriceType::Mid), None);
        assert_eq!(cache.price(&option_id, PriceType::Mid), None);
    }

    let calculator = GreeksCalculator::new(cache.clone(), engine.kernel().clock.clone());
    let greeks = calculator
        .instrument_greeks(
            option_id,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(now),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert_eq!(greeks.underlying_price, 150.0);
    assert!((greeks.price - 8.25).abs() < 1e-8);
    engine.dispose();
}

#[rstest]
fn test_option_expiry_uses_same_timestamp_index_price(
    #[values(false, true)] index_first: bool,
    #[values(0, 1)] index_lead_ns: u64,
    #[values(false, true)] streaming: bool,
) {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let entry_ns = expiration_ns.as_u64() - 2_000;
    let underlying_id = InstrumentId::from("SPXW.OPRA");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let underlying = IndexInstrument::builder()
        .instrument_id(underlying_id)
        .raw_symbol(Symbol::from("SPXW"))
        .currency(Currency::USD())
        .price_precision(2)
        .size_precision(0)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from(1))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    engine.add_instrument(&underlying.into()).unwrap();

    let legs = [
        (
            "SPXW-C6135.OPRA",
            "6135.00",
            "9.95",
            "10.05",
            OrderSide::Sell,
            "001",
        ),
        (
            "SPXW-C6145.OPRA",
            "6145.00",
            "0.45",
            "0.55",
            OrderSide::Buy,
            "002",
        ),
    ];

    let mut quotes = Vec::new();

    for (id, strike, bid, ask, side, tag) in legs {
        let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiration_ns)
        else {
            unreachable!();
        };

        option.id = InstrumentId::from(id);
        option.raw_symbol = option.id.symbol;
        option.underlying = Ustr::from("SPXW");
        option.underlying_instrument_id = Some(underlying_id);
        option.settlement_type = Some(SettlementType::Cash);
        option.asset_class = AssetClass::Index;
        option.strike_price = Price::from(strike);
        engine.add_instrument(&option.clone().into()).unwrap();

        let mut strategy = OpenOptionOnQuote::new(option.id, Quantity::from(1));
        strategy.core.change_order_id_tag(tag).unwrap();
        strategy.order_side = side;
        engine.add_strategy(strategy).unwrap();
        quotes.push(quote_with_size(option.id, bid, ask, "10", entry_ns));
    }

    let itm_id = InstrumentId::from(legs[0].0);
    let otm_id = InstrumentId::from(legs[1].0);
    quotes.push(quote_with_size(
        itm_id,
        "9.95",
        "10.05",
        "10",
        expiration_ns.as_u64(),
    ));

    let indices = [
        (entry_ns + 1_000, "6145.11"),
        (expiration_ns.as_u64() - index_lead_ns, "6142.62"),
    ]
    .map(|(ts, price)| {
        Data::IndexPrice(IndexPriceUpdate::new(
            underlying_id,
            Price::from(price),
            ts.into(),
            ts.into(),
        ))
    })
    .to_vec();

    let mut expiry_data = Vec::new();
    let chunk_end = UnixNanos::from(expiration_ns.as_u64() - 2);

    for data in if index_first {
        [indices, quotes]
    } else {
        [quotes, indices]
    } {
        let data = if streaming {
            let (before, after): (Vec<_>, Vec<_>) =
                data.into_iter().partition(|d| d.ts_init() <= chunk_end);
            expiry_data.push(after);
            before
        } else {
            data
        };

        engine.add_data(data, None, true, true).unwrap();
    }

    let start_ns = if streaming {
        engine
            .run(Some(entry_ns.into()), Some(chunk_end), None, true)
            .unwrap();
        engine.clear_data();

        for data in expiry_data {
            engine.add_data(data, None, true, true).unwrap();
        }

        chunk_end
    } else {
        entry_ns.into()
    };

    engine
        .run(Some(start_ns), Some(expiration_ns), None, streaming)
        .unwrap();

    if streaming {
        engine.end().unwrap();
    }

    assert_eq!(
        expiration_fill_price(&engine, venue, itm_id),
        Price::from("7.62")
    );
    assert_eq!(
        expiration_fill_price(&engine, venue, otm_id),
        Price::from("0.00")
    );
    let cache = engine.kernel().cache.borrow();
    assert!(
        cache
            .positions_open(None, None, None, None, None)
            .is_empty()
    );

    for (id, realized_pnl) in [(itm_id, "233 USD"), (otm_id, "-55 USD")] {
        let closed = cache.positions_closed(None, Some(&id), None, None, None);
        assert_eq!(closed.len(), 1);
        let position = &closed[0];
        assert_eq!(position.quantity, Quantity::zero(0));
        assert_eq!(position.peak_qty, Quantity::from(1));
        assert_eq!(position.quote_currency, Currency::USD());
        assert_eq!(position.settlement_currency, Currency::USD());
        assert_eq!(position.realized_pnl, Some(Money::from(realized_pnl)));
    }

    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from("1000178 USD"))
    );
}

fn expiration_fill_price(
    engine: &BacktestEngine,
    venue: Venue,
    instrument_id: InstrumentId,
) -> Price {
    let cache = engine.kernel().cache.borrow();
    let closed_orders = cache.orders_closed(Some(&venue), Some(&instrument_id), None, None, None);

    let expiration_fill = closed_orders
        .iter()
        .find_map(|order| match order.last_event() {
            OrderEventAny::Filled(fill)
                if fill.client_order_id.as_str().starts_with("EXPIRATION-") =>
            {
                Some(fill.clone())
            }
            _ => None,
        })
        .expect("expected expiration fill");

    expiration_fill.last_px
}

#[rstest]
fn test_option_expiry_timer_closes_position_without_data_at_expiration() {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let underlying = option_underlying_equity(venue);
    let option = option_contract(venue, expiration_ns);
    let underlying_id = underlying.id();
    let option_id = option.id();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option).unwrap();
    engine
        .add_strategy(OpenOptionOnQuote::new(option_id, Quantity::from(1)))
        .unwrap();

    let data = vec![
        quote_with_size(
            option_id,
            "5.00",
            "5.10",
            "1",
            expiration_ns.as_u64() - 2_000,
        ),
        trade(
            underlying_id,
            "140.00",
            "100",
            expiration_ns.as_u64() - 1_000,
        ),
    ];
    engine.add_data(data, None, true, true).unwrap();

    engine
        .run(
            Some(UnixNanos::from(expiration_ns.as_u64() - 3_000)),
            Some(UnixNanos::from(expiration_ns.as_u64() + 1_000)),
            None,
            false,
        )
        .unwrap();

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert!(
        open.is_empty(),
        "expected option expiration timer to close the position, found {}",
        open.len(),
    );

    let closed = cache.positions_closed(None, Some(&option_id), None, None, None);
    assert_eq!(closed.len(), 1);
}

#[rstest]
#[case::dated(5_000_000_000, "1", "100", "5.10", "6.00", dec!(10086))]
#[case::fractional(5_000_000_000, "0.1", "1", "1.00", "1.04", dec!(9996.004))]
fn test_flat_futures_style_option_clears_pending_equity(
    #[case] expiry: u64,
    #[case] qty: &str,
    #[case] multiplier: &str,
    #[case] entry: &str,
    #[case] exit: &str,
    #[case] equity: Decimal,
) {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let fee = FixedFeeModel::new(Money::from("2 USD"), Some(false)).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("10000 USD")])
                .fee_model(FeeModelAny::Fixed(fee).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let qty = Quantity::from(qty);
    let multiplier = Quantity::from(multiplier);

    let instrument = if qty.precision == 0 {
        let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiry.into())
        else {
            unreachable!();
        };

        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        option.multiplier = multiplier;
        option.into_any()
    } else {
        let mut option = crypto_option_btc_deribit(2, 1, Price::from("0.01"), qty);
        option.id = InstrumentId::from("CRYPTO-OPTION.SIM");
        option.quote_currency = Currency::USD();
        option.settlement_currency = Currency::USD();
        option.activation_ns = UnixNanos::default();
        option.expiration_ns = expiry.into();
        option.multiplier = multiplier;
        option.lot_size = qty;
        option.min_notional = None;
        option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
        option.into_any()
    };

    let id = instrument.id();
    engine.add_instrument(&instrument).unwrap();
    let mut strategy = OpenOptionOnQuote::new(id, qty);
    strategy.exit_at = Some(2_000_000_000.into());
    engine.add_strategy(strategy).unwrap();

    let quotes = vec![
        quote_with_size(id, entry, entry, &qty.to_string(), 1_000_000_000),
        quote_with_size(id, exit, exit, &qty.to_string(), 2_000_000_000),
    ];
    engine.add_data(quotes, None, true, true).unwrap();
    engine.run(None, None, None, true).unwrap();
    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&id), None, None, None);
    assert_eq!(closed.len(), 1);
    assert!(
        cache
            .positions_open(None, Some(&id), None, None, None)
            .is_empty()
    );
    drop(closed);
    drop(cache);
    let currency = Currency::USD();
    let total_equity = Money::from_decimal_exact(equity, currency).unwrap();
    assert_eq!(
        account_total(&engine, "SIM", currency),
        Some(Money::from("9996 USD"))
    );
    let mut portfolio = engine.kernel().portfolio.borrow_mut();
    assert_eq!(portfolio.equity(&venue, None)[&currency], total_equity);
    let snapshot = portfolio
        .build_snapshot(&AccountId::from("SIM-001"))
        .unwrap();
    assert_eq!(snapshot.total_equity, vec![total_equity]);
    drop(portfolio);

    engine.clear_data();
    let price = Price::from("7.00");

    let mark = InstrumentClose::new(
        id,
        price,
        InstrumentCloseType::Settlement,
        3_000_000_000.into(),
        3_000_000_000.into(),
    );

    let duplicate = InstrumentClose {
        ts_init: 3_000_000_001.into(),
        ..mark
    };

    engine
        .add_data(
            vec![
                Data::InstrumentClose(mark),
                Data::InstrumentClose(duplicate),
            ],
            None,
            true,
            true,
        )
        .unwrap();
    engine
        .run(Some(2_000_000_000.into()), None, None, true)
        .unwrap();
    assert_eq!(account_total(&engine, "SIM", currency), Some(total_equity));
    let equity = engine.kernel().portfolio.borrow_mut().equity(&venue, None);
    assert_eq!(equity[&currency], total_equity);
}

#[rstest]
fn test_futures_style_option_expires_during_shutdown_latency() {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();

    let latency = StaticLatencyModel::new(
        DurationNanos::from_secs(1),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );

    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("10000 USD")])
                .latency_model(LatencyModelHandle::new(latency))
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let InstrumentAny::OptionContract(mut option) =
        option_contract(venue, 3_500_000_000_u64.into())
    else {
        unreachable!();
    };

    option.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    option.settlement_type = Some(SettlementType::Cash);
    let id = option.id;
    let underlying = option_underlying_equity(venue);
    let underlying_id = underlying.id();
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option.into()).unwrap();
    engine
        .add_strategy(CloseOnStop::new(id, Quantity::from(1)))
        .unwrap();
    let data = vec![
        trade(underlying_id, "160.00", "1", 1_000_000_000),
        quote_with_size(id, "5.00", "5.10", "1", 1_000_000_001),
        quote_with_size(id, "5.00", "5.10", "1", 2_000_000_001),
        quote_with_size(id, "5.00", "5.10", "1", 3_000_000_000),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(None, Some(3_000_000_000.into()), None, false)
        .unwrap();
    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&id), None, None, None);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].avg_px_close, Some(dec!(10)));
    assert_eq!(closed[0].realized_pnl, Some(Money::from("490 USD")));
    assert_eq!(
        account_total(&engine, "SIM", Currency::USD()),
        Some(Money::from("10490 USD"))
    );
}

#[rstest]
#[case::upfront(
    Some(OptionPremiumStyle::Upfront), OrderSide::Buy, Currency::USD(), SettlementType::Cash, false,
    ["999488 USD", "999488 USD", "999488 USD", "1000488 USD"]
)]
#[case::legacy(
    None, OrderSide::Buy, Currency::USD(), SettlementType::Cash, false,
    ["999488 USD", "999488 USD", "999488 USD", "1000488 USD"]
)]
#[case::futures_long(
    Some(OptionPremiumStyle::FuturesStyle), OrderSide::Buy, Currency::USD(), SettlementType::Cash, false,
    ["999998 USD", "1000213 USD", "1000138 USD", "1000488 USD"]
)]
#[case::futures_short(
    Some(OptionPremiumStyle::FuturesStyle), OrderSide::Sell, Currency::USD(), SettlementType::Cash, true,
    ["999998 USD", "999773 USD", "999848 USD", "999498 USD"]
)]
#[case::futures_delivery(
    Some(OptionPremiumStyle::FuturesStyle), OrderSide::Buy, Currency::USD(), SettlementType::Physical, false,
    ["999998 USD", "1000213 USD", "1000138 USD", "999488 USD"]
)]
#[case::missing_payout_fixing(
    Some(OptionPremiumStyle::Upfront), OrderSide::Buy, Currency::EUR(), SettlementType::Cash, true,
    ["999488 USD", "999488 USD", "999488 USD", "999488 USD"]
)]
fn test_option_premium_cash_flows(
    #[case] premium_style: Option<OptionPremiumStyle>,
    #[case] side: OrderSide,
    #[case] payout_currency: Currency,
    #[case] settlement_type: SettlementType,
    #[case] early_expiry: bool,
    #[case] expected: [&str; 4],
    #[values(false, true)] use_settlement: bool,
) {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let expiration = 4_000_000_000;

    let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiration.into())
    else {
        unreachable!();
    };

    let fee = FixedFeeModel::new(Money::from("2 USD"), Some(false)).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .futures_settlement_option_ids(
                    if use_settlement && settlement_type == SettlementType::Physical {
                        BTreeSet::from([option.id])
                    } else {
                        BTreeSet::new()
                    },
                )
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1000000 USD"), Money::from("321 EUR")])
                .fee_model(FeeModelAny::Fixed(fee).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    option.exercise_style = Some(ExerciseStyle::European);
    option.settlement_type = Some(settlement_type);
    option.settlement_currency = payout_currency;
    option.premium_style = premium_style;

    let id = option.id;

    let underlying = if settlement_type == SettlementType::Physical {
        let mut future =
            futures_contract_es(Some(0.into()), Some((expiration + 1_000_000_000).into()));
        future.id = InstrumentId::from("FUTURE.SIM");
        future.multiplier = Quantity::from(100);
        option.asset_class = future.asset_class;
        option.underlying = future.underlying;
        future.into_any()
    } else {
        option_underlying_equity(venue)
    };

    let underlying_id = underlying.id();
    option.underlying_instrument_id = Some(underlying_id);
    engine.add_instrument(&underlying).unwrap();
    engine.add_instrument(&option.into()).unwrap();

    let mut strategy = OpenOptionOnQuote::new(id, Quantity::from(1));
    strategy.order_side = side;
    engine.add_strategy(strategy).unwrap();

    let first_mark = InstrumentClose::new(
        id,
        Price::from("7.25"),
        InstrumentCloseType::Settlement,
        2_000_000_000.into(),
        2_000_000_000.into(),
    );

    let duplicate = InstrumentClose {
        ts_init: 2_000_000_001.into(),
        ..first_mark
    };

    let later_mark = InstrumentClose::new(
        id,
        Price::from("6.50"),
        InstrumentCloseType::Settlement,
        3_000_000_000.into(),
        3_000_000_000.into(),
    );

    let mut marks = vec![
        Data::InstrumentClose(first_mark),
        Data::InstrumentClose(duplicate),
    ];
    let mut expiry_data = Vec::new();

    if use_settlement && settlement_type == SettlementType::Physical {
        // A premature expiry notice must not suppress the option's own variation settlement
        marks.push(Data::InstrumentClose(InstrumentClose::new(
            id,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            expiration.into(),
            2_500_000_000.into(),
        )));
        expiry_data.push(Data::InstrumentClose(InstrumentClose::new(
            underlying_id,
            Price::from("160.00"),
            InstrumentCloseType::Settlement,
            expiration.into(),
            expiration.into(),
        )));
    }

    if early_expiry {
        let ts = 3_500_000_000_u64.into();

        let close = InstrumentClose::new(
            id,
            Price::from("10.00"),
            InstrumentCloseType::ContractExpired,
            ts,
            ts,
        );

        expiry_data.push(Data::InstrumentClose(close));
    } else {
        expiry_data.push(trade(underlying_id, "160.00", "1", expiration + 1));
    }

    let mut start = None;

    for (stage, (data, balance)) in [
        (
            vec![
                trade(underlying_id, "160.00", "1", 1_000_000_000),
                quote_with_size(id, "5.00", "5.10", "1", 1_000_000_001),
            ],
            expected[0],
        ),
        (marks, expected[1]),
        (vec![Data::InstrumentClose(later_mark)], expected[2]),
        (expiry_data, expected[3]),
    ]
    .into_iter()
    .enumerate()
    {
        let end = data.last().map(HasTsInit::ts_init);
        engine.add_data(data, None, true, true).unwrap();
        engine.run(start, end, None, true).unwrap();
        start = end;
        assert_eq!(
            account_total(&engine, "SIM", Currency::USD()),
            Some(Money::from(balance))
        );
        assert_eq!(
            account_total(&engine, "SIM", Currency::EUR()),
            Some(Money::from("321 EUR"))
        );

        if stage < 3 {
            let equity = engine.kernel().portfolio.borrow_mut().equity(&venue, None);
            assert_eq!(equity[&Currency::USD()], Money::from("999988 USD"));
            assert_eq!(equity[&Currency::EUR()], Money::from("321 EUR"));
        }

        engine.clear_data();
    }

    let cache = engine.kernel().cache.borrow();
    let account = cache.account_for_venue(&venue).unwrap();

    let AccountAny::Margin(account) = &*account else {
        unreachable!();
    };

    assert_eq!(
        account.commission(&Currency::USD()),
        Some(Money::from("2 USD"))
    );
    let open = cache.positions_open(None, Some(&id), None, None, None);
    let closed = cache.positions_closed(None, Some(&id), None, None, None);

    if payout_currency != Currency::USD() {
        assert!(closed.is_empty());
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].quantity, Quantity::from(1));
        return;
    }

    assert!(open.is_empty());
    assert_eq!(closed.len(), 1);

    let close_price = match settlement_type {
        SettlementType::Cash => dec!(10),
        SettlementType::Physical => dec!(0),
    };

    assert_eq!(closed[0].avg_px_close, Some(close_price));
    assert_eq!(closed[0].settlement_currency, Currency::USD());
    assert_eq!(
        closed[0].realized_pnl,
        Some(Money::from(match (settlement_type, side) {
            (SettlementType::Physical, _) => "-512 USD",
            (SettlementType::Cash, OrderSide::Buy) => "488 USD",
            (SettlementType::Cash, OrderSide::Sell) => "-502 USD",
        }))
    );
    let delivered = cache.positions_open(None, Some(&underlying_id), None, None, None);

    if settlement_type == SettlementType::Physical {
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].quantity, Quantity::from(1));
        assert_eq!(delivered[0].entry, OrderSide::Buy);
        assert_eq!(delivered[0].avg_px_open, dec!(150));
        assert_eq!(delivered[0].settlement_currency, Currency::USD());
    } else {
        assert!(delivered.is_empty());
    }
}

#[rstest]
#[case::margin(AccountType::Margin, true, ["999490 USD", "1001490 USD", "986490 USD"])]
#[case::cash(AccountType::Cash, true, ["999490 USD", "999490 USD", "999490 USD"])]
#[case::no_scheduled_expiry(AccountType::Margin, false, ["999490 USD", "1001490 USD", "986490 USD"])]
fn test_cross_venue_futures_style_option_clears_for_delivery_account(
    #[case] account_type: AccountType,
    #[case] scheduled_expiry: bool,
    #[case] owner_balances: [&str; 3],
) {
    let venue = Venue::from("IB");
    let expiry = CALL_OPTION_EXPIRATION + 1_000_000_000;
    let equity = option_underlying_equity(venue);

    let InstrumentAny::OptionContract(mut delivered) = option_contract(venue, expiry.into()) else {
        unreachable!();
    };

    if !scheduled_expiry {
        delivered.expiration_ns = UnixNanos::default();
    }

    delivered.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    delivered.settlement_type = Some(SettlementType::Cash);
    delivered.underlying_instrument_id = Some(equity.id());
    let (mut engine, parent, id) = prepare_call_option_expiry_timer(
        "160.00",
        account_type,
        OmsType::Netting,
        &delivered.into_any(),
        false,
    );
    engine.add_instrument(&equity).unwrap();

    if scheduled_expiry {
        let mut listed = OpenOptionOnQuote::new(id, Quantity::from(1));

        listed.core = StrategyCore::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("LISTED-OPTION-002")),
            order_id_tag: Some("002".to_string()),
            ..Default::default()
        });

        engine.add_strategy(listed).unwrap();
    }

    let prior = InstrumentClose::new(
        id,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        (CALL_OPTION_EXPIRATION - 2_500).into(),
        (CALL_OPTION_EXPIRATION - 2_500).into(),
    );

    let duplicate = InstrumentClose {
        ts_init: (CALL_OPTION_EXPIRATION + 2).into(),
        ..prior
    };

    let clear = InstrumentClose {
        close_price: Price::from("170.00"),
        ts_event: (CALL_OPTION_EXPIRATION + 3).into(),
        ts_init: (CALL_OPTION_EXPIRATION + 3).into(),
        ..prior
    };

    let expiry_data = if scheduled_expiry {
        trade(equity.id(), "170.00", "1", expiry + 1)
    } else {
        let close = InstrumentClose::new(
            id,
            Price::from("20.00"),
            InstrumentCloseType::ContractExpired,
            expiry.into(),
            expiry.into(),
        );

        Data::InstrumentClose(close)
    };

    let owner = AccountId::from("OPRA-001");
    let usd = Currency::USD();
    let mut start = None;

    let listing_balances = if scheduled_expiry {
        ["1000000 USD", "1001000 USD", "986000 USD"]
    } else {
        ["1000000 USD"; 3]
    };

    for ((data, owner_balance), listing_balance) in [
        vec![
            Data::InstrumentClose(prior),
            quote_with_size(id, "159.00", "160.00", "1", CALL_OPTION_EXPIRATION - 2_250),
            Data::InstrumentClose(duplicate),
        ],
        vec![Data::InstrumentClose(clear)],
        vec![trade(equity.id(), "170.00", "1", expiry - 1), expiry_data],
    ]
    .into_iter()
    .zip(owner_balances)
    .zip(listing_balances)
    {
        let end = data.last().map(HasTsInit::ts_init);
        engine.add_data(data, None, true, true).unwrap();
        engine.run(start, end, None, true).unwrap();
        start = end;
        assert_eq!(
            account_total(&engine, "OPRA", usd),
            Some(Money::from(owner_balance))
        );
        assert_eq!(
            account_total(&engine, "IB", usd),
            Some(Money::from(listing_balance))
        );
        engine.clear_data();
    }

    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed(None, Some(&id), None, Some(&owner), None);

    let mut accepted_owners: Vec<_> = cache
        .orders(None, Some(&id), None, None, None)
        .into_iter()
        .filter(|order| {
            order
                .client_order_id()
                .as_str()
                .starts_with("EXPIRATION-IB-")
        })
        .flat_map(|order| {
            order
                .events()
                .into_iter()
                .filter_map(|event| match event {
                    OrderEventAny::Accepted(accepted) => Some(accepted.account_id),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();

    accepted_owners.sort_unstable();
    let listing = AccountId::from("IB-001");

    if account_type == AccountType::Cash {
        assert_eq!(accepted_owners, vec![listing]);
        assert!(closed.is_empty());
        let parent = cache.positions_open(None, Some(&parent), None, Some(&owner), None);
        assert_eq!(parent.len(), 1);
        assert_eq!(parent[0].quantity, Quantity::from(1));
        return;
    }

    let expected_owners = if scheduled_expiry {
        vec![listing, owner]
    } else {
        vec![owner]
    };

    assert_eq!(accepted_owners, expected_owners);

    let [position] = closed.as_slice() else {
        panic!("expected one closed delivered option for the originating account");
    };

    assert_eq!(position.peak_qty, Quantity::from(1));
    assert_eq!(position.avg_px_open, dec!(150));
    assert_eq!(position.avg_px_close, Some(dec!(20)));
}

#[rstest]
#[case::early(true)]
#[case::scheduled(false)]
fn test_option_physical_delivery_rejects_expired_futures_style_option(#[case] early: bool) {
    let venue = Venue::from("IB");

    let expiry = if early {
        CALL_OPTION_EXPIRATION + 1_000_000_000
    } else {
        CALL_OPTION_EXPIRATION
    };

    let InstrumentAny::OptionContract(mut underlying) = option_contract(venue, expiry.into())
    else {
        unreachable!();
    };

    underlying.premium_style = Some(OptionPremiumStyle::FuturesStyle);
    let (mut engine, parent, id) = prepare_call_option_expiry_timer(
        "160.00",
        AccountType::Margin,
        OmsType::Netting,
        &underlying.into_any(),
        false,
    );

    if early {
        let close_time = (CALL_OPTION_EXPIRATION - 500).into();
        let mark_time = (CALL_OPTION_EXPIRATION - 250).into();

        let close = InstrumentClose::new(
            id,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            close_time,
            close_time,
        );

        let late_mark = InstrumentClose::new(
            id,
            Price::from("160.00"),
            InstrumentCloseType::Settlement,
            mark_time,
            mark_time,
        );

        engine
            .add_data(
                vec![
                    Data::InstrumentClose(close),
                    Data::InstrumentClose(late_mark),
                ],
                None,
                true,
                true,
            )
            .unwrap();
    }

    engine
        .run(None, Some((CALL_OPTION_EXPIRATION + 1).into()), None, false)
        .unwrap();

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_open(
        None,
        Some(&parent),
        None,
        Some(&AccountId::from("OPRA-001")),
        None,
    );

    let [position] = positions.as_slice() else {
        panic!("expected the parent option to remain open");
    };

    assert_eq!(position.quantity, Quantity::from(1));
    assert!(cache.orders(None, Some(&id), None, None, None).is_empty());
    assert!(
        cache
            .positions(None, Some(&id), None, None, None)
            .is_empty()
    );
    let listing = cache.account_for_venue(&venue).unwrap();

    let AccountAny::Margin(listing) = &*listing else {
        panic!("expected a listing margin account");
    };

    assert!(listing.option_variation(&id).is_none());
    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from("999490 USD"))
    );
    assert_eq!(
        account_total(&engine, "IB", Currency::USD()),
        Some(Money::from("1000000 USD"))
    );
}

#[rstest]
#[case::margin(AccountType::Margin, "999490 USD")]
#[case::cash(AccountType::Cash, "984490 USD")]
fn test_itm_option_expiry_timer_exercises_without_data_at_expiration(
    #[case] account_type: AccountType,
    #[case] expected_balance: &str,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
) {
    let (engine, option_id, underlying_id) = run_call_option_expiry_timer(
        "160.00",
        2_000_001_000.into(),
        account_type,
        oms_type,
        &option_underlying_equity(Venue::from("IB")),
    );

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let option_open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert!(
        option_open.is_empty(),
        "expected option expiration timer to close the option position, found {}",
        option_open.len(),
    );

    let option_closed = cache.positions_closed(None, Some(&option_id), None, None, None);
    assert_eq!(option_closed.len(), 1);
    let closed = &option_closed[0];
    assert_eq!(closed.quantity, Quantity::zero(0));
    assert_eq!(closed.peak_qty, Quantity::from(1));
    assert_eq!(closed.avg_px_close, Some(dec!(0)));
    assert_eq!(closed.quote_currency, Currency::USD());
    assert_eq!(closed.settlement_currency, Currency::USD());
    assert_eq!(closed.realized_pnl, Some(Money::from("-510 USD")));

    let underlying_open = cache.positions_open(None, Some(&underlying_id), None, None, None);

    let expected_positions = if oms_type == OmsType::Hedging { 2 } else { 1 };
    assert_eq!(underlying_open.len(), expected_positions);
    let delivered = underlying_open
        .iter()
        .find(|position| position.account_id == closed.account_id)
        .expect("Expected delivery to the originating account");
    assert_eq!(delivered.instrument_id, InstrumentId::from("AAPL.IB"));
    assert_eq!(cache.oms_type(&closed.id), Some(oms_type));
    assert_eq!(cache.oms_type(&delivered.id), Some(oms_type));
    assert_eq!(delivered.account_id, closed.account_id);
    assert_eq!(delivered.entry, OrderSide::Buy);
    assert_eq!(delivered.quantity, Quantity::from(100));
    assert_eq!(delivered.avg_px_open, dec!(150));
    assert_eq!(delivered.quote_currency, Currency::USD());
    assert_eq!(delivered.settlement_currency, Currency::USD());
    assert_eq!(
        delivered.unrealized_pnl(Price::from("160.00")).unwrap(),
        Money::from("1000 USD"),
    );

    if oms_type == OmsType::Hedging {
        let existing = underlying_open
            .iter()
            .find(|position| position.account_id == AccountId::from("IB-001"))
            .expect("Expected the other account's position to remain open");
        assert_eq!(existing.strategy_id, closed.strategy_id);
        assert_eq!(cache.oms_type(&existing.id), Some(OmsType::Netting));
        assert_eq!(existing.quantity, Quantity::from(25));
        assert_eq!(existing.avg_px_open, dec!(155));
    }

    assert_eq!(
        cache.positions_open(None, None, None, None, None).len(),
        expected_positions
    );
    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from(expected_balance))
    );
}

#[rstest]
fn test_option_expiry_rejects_delivery_into_another_accounts_netting_position(
    #[values(false, true)] conflicting_delivery_in_same_batch: bool,
) {
    let underlying = option_underlying_equity(Venue::from("IB"));
    let (mut engine, option_id, underlying_id) = prepare_call_option_expiry_timer(
        "160.00",
        AccountType::Margin,
        OmsType::Hedging,
        &underlying,
        !conflicting_delivery_in_same_batch,
    );
    let expiration = CALL_OPTION_EXPIRATION;
    engine
        .run(
            Some((expiration - 3_000).into()),
            Some((expiration - 1).into()),
            None,
            true,
        )
        .unwrap();

    let cache = engine.kernel().cache();
    let option = cache
        .borrow()
        .positions_open(None, Some(&option_id), None, None, None)[0]
        .clone();
    assert_eq!(cache.borrow().oms_type(&option.id), Some(OmsType::Hedging));

    if conflicting_delivery_in_same_batch {
        let mut cache = cache.borrow_mut();
        let mut fill = option.events[0].clone();
        fill.position_id = Some(PositionId::from("OTHER-OPTION-POSITION"));
        fill.account_id = AccountId::from("IB-001");
        fill.client_order_id = ClientOrderId::from("OTHER-OPTION-OPEN");
        fill.trade_id = TradeId::from("OTHER-OPTION-TRADE");
        let position = Position::new(cache.instrument(&option_id).unwrap(), fill);
        cache
            .add_position_without_order(&position, OmsType::Hedging)
            .unwrap();
    }

    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_oms_type(option.strategy_id, OmsType::Netting);
    engine
        .run(None, Some((expiration + 1_000).into()), None, false)
        .unwrap();

    let cache = cache.borrow();
    let retained = cache.position(&option.id).unwrap();
    let existing = cache.positions_open(None, Some(&underlying_id), None, None, None);
    assert_eq!(retained.quantity, Quantity::from(1));

    if conflicting_delivery_in_same_batch {
        assert!(existing.is_empty());
        let competing = cache
            .position(&PositionId::from("OTHER-OPTION-POSITION"))
            .unwrap();
        assert_eq!(competing.quantity, Quantity::from(1));
    } else {
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].account_id, AccountId::from("IB-001"));
        assert_eq!(existing[0].quantity, Quantity::from(25));
        assert_eq!(existing[0].avg_px_open, dec!(155));
    }

    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
}

#[rstest]
fn test_option_expiry_resolves_origin_account_after_opening_order_purge() {
    let underlying = option_underlying_equity(Venue::from("IB"));
    let (mut engine, option_id, underlying_id) = prepare_call_option_expiry_timer(
        "160.00",
        AccountType::Margin,
        OmsType::Hedging,
        &underlying,
        true,
    );
    let expiration = CALL_OPTION_EXPIRATION;
    engine
        .run(
            Some((expiration - 3_000).into()),
            Some((expiration - 1).into()),
            None,
            true,
        )
        .unwrap();

    let cache = engine.kernel().cache();

    let account_id = {
        let mut cache = cache.borrow_mut();
        let position =
            cache.positions_open_refs(None, Some(&option_id), None, None, None)[0].cloned();
        cache.purge_order(position.opening_order_id, false).unwrap();
        assert!(cache.client_id(&position.opening_order_id).is_none());
        cache.add_client_route(ClientId::from("IB"), option_id.venue);
        position.account_id
    };

    let delivery_client = ClientId::from("IB-HEDGE");
    engine
        .kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(StubExecutionClient::new(
            delivery_client,
            account_id,
            underlying_id.venue,
            OmsType::Hedging,
            None,
        )))
        .unwrap();

    engine
        .run(None, Some((expiration + 1_000).into()), None, false)
        .unwrap();

    let cache = cache.borrow();
    let delivered = cache.positions_open(None, Some(&underlying_id), None, Some(&account_id), None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].quantity, Quantity::from(100));
    assert_eq!(delivered[0].avg_px_open, dec!(150));
    assert_eq!(cache.oms_type(&delivered[0].id), Some(OmsType::Hedging));
    assert_eq!(
        cache.client_id(&delivered[0].opening_order_id),
        Some(&delivery_client)
    );
    assert!(
        cache
            .positions_open(None, Some(&option_id), None, None, None)
            .is_empty()
    );
}

fn prepare_futures_option(
    kind: OptionKind,
    underlying: InstrumentId,
    use_settlement: bool,
) -> (BacktestEngine, InstrumentId) {
    let venue = Venue::from("SIM");
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    let expiry = CALL_OPTION_EXPIRATION;
    let mut future = futures_contract_es(Some(0.into()), Some((expiry + 1_000).into()));
    future.id = underlying;
    future.multiplier = Quantity::from(100);
    let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiry.into()) else {
        unreachable!();
    };

    option.asset_class = future.asset_class;
    option.underlying = future.underlying;
    option.underlying_instrument_id = Some(underlying);
    option.option_kind = kind;
    let id = option.id;
    let mut add_venue = |id| {
        engine
            .add_venue(
                SimulatedVenueConfig::builder()
                    .venue(id)
                    .futures_settlement_option_ids(if id == venue && use_settlement {
                        BTreeSet::from([option.id])
                    } else {
                        BTreeSet::new()
                    })
                    .oms_type(OmsType::Netting)
                    .account_type(AccountType::Margin)
                    .book_type(BookType::L1_MBP)
                    .starting_balances(vec![Money::from("1_000_000 USD")])
                    .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                    .build()
                    .unwrap(),
            )
            .unwrap();
    };
    add_venue(venue);
    if underlying.venue != venue {
        add_venue(underlying.venue);
    }

    engine.add_instrument(&future.into_any()).unwrap();
    engine.add_instrument(&option.into()).unwrap();
    engine
        .add_strategy(OpenOptionOnQuote::new(id, Quantity::from(1)))
        .unwrap();

    (engine, id)
}

#[rstest]
#[case::cash(SettlementType::Cash, true, "physical option")]
#[case::missing_underlying(SettlementType::Physical, false, "physical option")]
#[case::equity(SettlementType::Physical, true, "futures contract")]
fn test_futures_option_exercise_rejects_ineligible_contracts(
    #[case] settlement_type: SettlementType,
    #[case] has_underlying: bool,
    #[case] message: &str,
) {
    let venue = Venue::from("SIM");
    let equity = option_underlying_equity(venue);
    let InstrumentAny::OptionContract(mut option) =
        option_contract(venue, CALL_OPTION_EXPIRATION.into())
    else {
        unreachable!();
    };
    option.settlement_type = Some(settlement_type);
    option.underlying_instrument_id = has_underlying.then(|| equity.id());
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .futures_settlement_option_ids(BTreeSet::from([option.id]))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine.add_instrument(&equity).unwrap();
    let option_id = option.id;
    let error = engine.add_instrument(&option.into()).unwrap_err();
    assert!(error.to_string().contains(message), "{error}");
    assert!(
        engine
            .kernel()
            .cache
            .borrow()
            .instrument(&option_id)
            .is_none()
    );
}

#[rstest]
#[case::exercise_call(
    OptionKind::Call,
    Some("140"),
    Some("160"),
    0,
    Some(PositionSide::Long)
)]
#[case::exercise_put(
    OptionKind::Put,
    Some("160"),
    Some("140"),
    0,
    Some(PositionSide::Short)
)]
#[case::let_expire(
    OptionKind::Call,
    Some("160"),
    Some("140"),
    0,
    Some(PositionSide::Flat)
)]
#[case::at_strike(OptionKind::Put, Some("140"), Some("150"), 0, Some(PositionSide::Flat))]
#[case::no_trade(OptionKind::Call, None, Some("160"), 0, Some(PositionSide::Long))]
#[case::negative(OptionKind::Put, None, Some("-37"), 0, Some(PositionSide::Short))]
#[case::missing(OptionKind::Call, Some("160"), None, 0, None)]
#[case::previous(OptionKind::Call, Some("160"), Some("165"), -1, None)]
#[case::later(OptionKind::Call, Some("160"), Some("165"), 1, None)]
fn test_futures_option_exercise_price(
    #[case] kind: OptionKind,
    #[case] last: Option<&str>,
    #[case] settlement: Option<&str>,
    #[case] offset: i64,
    #[case] expected: Option<PositionSide>,
) {
    let expiry = CALL_OPTION_EXPIRATION;
    let underlying_id = InstrumentId::from("FUTURE.SIM");
    let (mut engine, id) = prepare_futures_option(kind, underlying_id, true);
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    if let Some(last) = last {
        data.push(trade(underlying_id, last, "1", expiry - 50));
    }

    if let Some(price) = settlement {
        let ts = expiry.checked_add_signed(offset).unwrap().into();
        data.push(Data::InstrumentClose(InstrumentClose::new(
            underlying_id,
            Price::from(price),
            InstrumentCloseType::Settlement,
            ts,
            ts,
        )));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(None, Some((expiry + 2).into()), None, false)
        .unwrap();

    let cache = engine.kernel().cache.borrow();
    let open = cache.positions_open_refs(None, Some(&id), None, None, None);
    let closed = cache.positions_closed_refs(None, Some(&id), None, None, None);
    let delivered = cache.positions_open_refs(None, Some(&underlying_id), None, None, None);

    assert_eq!(open.len(), usize::from(expected.is_none()));
    assert_eq!(closed.len(), usize::from(expected.is_some()));
    if let Some(position) = closed.first() {
        assert_eq!(position.avg_px_close, Some(Decimal::ZERO));
    }

    match expected {
        None | Some(PositionSide::Flat) => assert!(delivered.is_empty()),
        Some(side) => {
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0].quantity, Quantity::from(1));
            assert_eq!(delivered[0].side, side);
            assert_eq!(delivered[0].avg_px_open, dec!(150));
        }
    }
}

#[rstest]
#[case::scheduled(false, 0)]
#[case::delayed(false, 10)]
#[case::early(true, 0)]
#[case::early_delayed(true, 10)]
fn test_futures_option_exercise_timing(
    #[case] early: bool,
    #[case] delay: u64,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let underlying = InstrumentId::from(symbol);
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION - if early { 20 } else { 0 };
    let received = expiry + delay;
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        trade(underlying, "140.00", "1", expiry - 50),
    ];

    if early {
        data.push(Data::InstrumentClose(InstrumentClose::new(
            id,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            expiry.into(),
            expiry.into(),
        )));
    } else {
        data.push(quote_with_size(id, "4.00", "4.10", "1", expiry));
    }

    let settlement = InstrumentClose::new(
        underlying,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        expiry.into(),
        received.into(),
    );
    data.push(Data::InstrumentClose(settlement));
    data.push(Data::InstrumentClose(InstrumentClose {
        ts_init: (received + 1).into(),
        ..settlement
    }));

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed_refs(None, Some(&id), None, None, None);
    let delivered = cache.positions_open_refs(None, Some(&underlying), None, None, None);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].ts_closed, Some(received.into()));
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].ts_opened, received);
    assert_eq!(delivered[0].quantity, Quantity::from(1));
    assert_eq!(delivered[0].avg_px_open, dec!(150));
}

#[rstest]
#[case::trade_based(false, InstrumentCloseType::Settlement, Price::from("140"), 0, true)]
#[case::session(true, InstrumentCloseType::EndOfSession, Price::from("160"), 0, false)]
#[case::invalid(true, InstrumentCloseType::Settlement, ERROR_PRICE, 0, false)]
#[case::premature(true, InstrumentCloseType::Settlement, Price::from("160"), 1, false)]
fn test_futures_option_exercise_source(
    #[case] use_settlement: bool,
    #[case] close_type: InstrumentCloseType,
    #[case] price: Price,
    #[case] lead: u64,
    #[case] delivered: bool,
) {
    let underlying = InstrumentId::from("FUTURE.SIM");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, use_settlement);
    let expiry = CALL_OPTION_EXPIRATION;
    let data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        trade(underlying, "160.00", "1", expiry - 50),
        Data::InstrumentClose(InstrumentClose::new(
            underlying,
            price,
            close_type,
            expiry.into(),
            (expiry - lead).into(),
        )),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, Some(expiry.into()), None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    assert_eq!(
        cache.has_positions_open(None, Some(&id), None, None, None),
        !delivered
    );
    assert_eq!(
        cache.has_positions_open(None, Some(&underlying), None, None, None),
        delivered
    );
}

#[rstest]
fn test_futures_option_exercise_backfill_preserves_latest_close() {
    let underlying = InstrumentId::from("FUTURE.CME");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let later = InstrumentClose::new(
        underlying,
        Price::from("140.00"),
        InstrumentCloseType::Settlement,
        (expiry + 1).into(),
        (expiry + 1).into(),
    );
    let data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        Data::InstrumentClose(later),
        Data::InstrumentClose(InstrumentClose {
            close_price: Price::from("160.00"),
            ts_event: expiry.into(),
            ts_init: (expiry + 2).into(),
            ..later
        }),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    let delivered = cache.positions_open_refs(None, Some(&underlying), None, None, None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].ts_opened, expiry + 2);
    assert_eq!(cache.instrument_close(&underlying), Some(&later));
}

#[rstest]
#[case::late_option_notice(true, 1)]
#[case::early_future_expiry(false, 0)]
#[case::at_future_expiry(false, 1_000)]
fn test_futures_option_exercise_rejects_invalid_expiry(
    #[case] option_notice: bool,
    #[case] delay: u64,
) {
    let underlying = InstrumentId::from("FUTURE.CME");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    if delay < 1_000 {
        let ts = if option_notice {
            expiry + 1
        } else {
            expiry - 10
        };
        data.push(Data::InstrumentClose(InstrumentClose::new(
            if option_notice { id } else { underlying },
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            ts.into(),
            ts.into(),
        )));
    }

    data.push(Data::InstrumentClose(InstrumentClose::new(
        underlying,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        (expiry + u64::from(option_notice)).into(),
        (expiry + delay).into(),
    )));
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    assert!(
        cache
            .positions_refs(None, Some(&underlying), None, None, None)
            .is_empty()
    );
}

#[rstest]
fn test_futures_option_exercise_rejects_conflicting_prices(#[values(false, true)] backfill: bool) {
    let underlying = InstrumentId::from("FUTURE.SIM");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, underlying, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let mark = InstrumentClose::new(
        underlying,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        expiry.into(),
        expiry.into(),
    );
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    if backfill {
        data.push(Data::InstrumentClose(InstrumentClose {
            ts_event: (expiry + 1).into(),
            ts_init: (expiry + 1).into(),
            ..mark
        }));
    }

    for price in ["160.00", "140.00"] {
        data.push(Data::InstrumentClose(InstrumentClose {
            close_price: Price::from(price),
            ts_init: (expiry + if backfill { 2 } else { 0 }).into(),
            ..mark
        }));
    }

    engine.add_data(data, None, true, true).unwrap();
    let error = engine.run(None, None, None, false).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Conflicting futures settlement prices")
    );
}

#[rstest]
fn test_futures_option_exercise_ignores_unrelated_future() {
    let (mut engine, id) =
        prepare_futures_option(OptionKind::Call, InstrumentId::from("FUTURE.CME"), true);
    let expiry = CALL_OPTION_EXPIRATION;
    let mut other = futures_contract_es(Some(0.into()), Some((expiry + 1_000).into()));
    other.id = InstrumentId::from("OTHER.CME");
    let other_id = other.id;
    engine.add_instrument(&other.into_any()).unwrap();

    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];

    for price in ["160.00", "140.00"] {
        data.push(Data::InstrumentClose(InstrumentClose::new(
            other_id,
            Price::from(price),
            InstrumentCloseType::Settlement,
            expiry.into(),
            expiry.into(),
        )));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    assert!(cache.instrument_close(&other_id).is_none());
}

#[rstest]
#[case::notice_first(false, 0)]
#[case::mark_first(true, 0)]
#[case::late_notice(true, 1)]
#[case::intervening_mark(true, 2)]
fn test_futures_option_exercise_early_notice_and_backfill(
    #[case] mark_first: bool,
    #[case] notice_delay: u64,
) {
    let future = InstrumentId::from("FUTURE.CME");
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, future, true);
    let early = CALL_OPTION_EXPIRATION - 20;
    let received = early + 2;
    let later = InstrumentClose::new(
        future,
        Price::from("140.00"),
        InstrumentCloseType::Settlement,
        (early + 1).into(),
        (early + 1).into(),
    );
    let notice = Data::InstrumentClose(InstrumentClose::new(
        id,
        Price::from("0.00"),
        InstrumentCloseType::ContractExpired,
        early.into(),
        (received + notice_delay).into(),
    ));
    let backfill = Data::InstrumentClose(InstrumentClose {
        close_price: Price::from("160.00"),
        ts_event: early.into(),
        ts_init: received.into(),
        ..later
    });
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", early - 100),
        Data::InstrumentClose(later),
        notice,
        backfill,
    ];

    if mark_first {
        data.swap(2, 3);
    }

    let mut latest = later;
    if notice_delay > 1 {
        latest.ts_event = received.into();
        latest.ts_init = (received + 1).into();
        data.insert(3, Data::InstrumentClose(latest));
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let delivered = cache.positions_open_refs(None, Some(&future), None, None, None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].ts_opened, received + notice_delay);
    assert_eq!(cache.instrument_close(&future), Some(&latest));
}

#[rstest]
#[case::out_of_the_money("140.00", true)]
#[case::in_the_money("160.00", false)]
fn test_futures_option_exercise_after_future_expires(
    #[case] price: &str,
    #[case] can_close: bool,
    #[values(false, true)] mark_first: bool,
    #[values(0, 10, 1_000)] delay: u64,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let future = InstrumentId::from(symbol);
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, future, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let received = expiry + delay;
    let terminal = InstrumentClose::new(
        future,
        Price::from("0.00"),
        InstrumentCloseType::ContractExpired,
        received.into(),
        received.into(),
    );
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        Data::InstrumentClose(terminal),
        Data::InstrumentClose(InstrumentClose::new(
            future,
            Price::from(price),
            InstrumentCloseType::Settlement,
            expiry.into(),
            received.into(),
        )),
    ];

    if mark_first {
        data.swap(1, 2);
    }

    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let closed = cache.positions_closed_refs(None, Some(&id), None, None, None);
    if can_close {
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].ts_closed, Some(received.into()));
    } else {
        assert!(closed.is_empty());
        assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    }
    assert!(
        cache
            .positions_refs(None, Some(&future), None, None, None)
            .is_empty()
    );
    assert_eq!(cache.instrument_expiry_close(&future), Some(&terminal));
}

#[rstest]
#[case::quote(false, false)]
#[case::expiry_notice(true, false)]
#[case::early_notice(true, true)]
fn test_futures_option_exercise_interleaved(
    #[case] notice: bool,
    #[case] early: bool,
    #[values(false, true)] terminal: bool,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let future = InstrumentId::from(symbol);
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, future, true);
    let expiry = CALL_OPTION_EXPIRATION - if early { 20 } else { 0 };
    let received = expiry + 10;
    let mark = InstrumentClose::new(
        future,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        expiry.into(),
        received.into(),
    );
    let mut data = vec![
        quote_with_size(id, "5.00", "5.10", "1", expiry - 100),
        Data::InstrumentClose(mark),
        if notice {
            Data::InstrumentClose(InstrumentClose::new(
                id,
                Price::from("0.00"),
                InstrumentCloseType::ContractExpired,
                expiry.into(),
                received.into(),
            ))
        } else {
            quote_with_size(id, "4.00", "4.10", "1", received)
        },
    ];

    if terminal {
        data.push(Data::InstrumentClose(InstrumentClose::new(
            future,
            Price::from("0.00"),
            InstrumentCloseType::ContractExpired,
            received.into(),
            received.into(),
        )));
    } else {
        data.push(Data::InstrumentClose(mark));
    }

    let states = Rc::new(RefCell::new(Vec::new()));
    let observed = states.clone();
    let cache_ref = engine.kernel().cache.clone();
    engine.set_replay_observer(Some(Box::new(move || {
        let cache = cache_ref.borrow();
        observed.borrow_mut().push((
            cache
                .positions_closed_refs(None, Some(&id), None, None, None)
                .len(),
            cache
                .positions_refs(None, Some(&future), None, None, None)
                .len(),
        ));
    })));
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();
    let cache = engine.kernel().cache.borrow();
    let expected = usize::from(!terminal);
    assert_eq!(
        *states.borrow(),
        vec![(0, 0), (0, 0), (0, 0), (expected, expected)]
    );
    assert_eq!(
        cache.has_positions_open(None, Some(&id), None, None, None),
        terminal
    );

    if !terminal {
        let delivered = cache.positions_open_refs(None, Some(&future), None, None, None);
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].ts_opened, received);
        assert_eq!(delivered[0].quantity, Quantity::from(1));
        assert_eq!(delivered[0].avg_px_open, dec!(150));
    }
}

#[rstest]
#[case::expired_earlier(-1, false)]
#[case::same_close_first(0, false)]
#[case::same_mark_first(0, true)]
#[case::expires_later(1, true)]
fn test_futures_option_exercise_adjacent_timestamps(
    #[case] offset: i64,
    #[case] mark_first: bool,
    #[values(false, true)] streaming: bool,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let future = InstrumentId::from(symbol);
    let (mut engine, id) = prepare_futures_option(OptionKind::Call, future, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let received = expiry + 10;
    let terminal_ts = received.checked_add_signed(offset).unwrap();
    let mark = Data::InstrumentClose(InstrumentClose::new(
        future,
        Price::from("160.00"),
        InstrumentCloseType::Settlement,
        expiry.into(),
        received.into(),
    ));
    let terminal = Data::InstrumentClose(InstrumentClose::new(
        future,
        Price::from("0.00"),
        InstrumentCloseType::ContractExpired,
        terminal_ts.into(),
        terminal_ts.into(),
    ));
    let mut data = vec![quote_with_size(id, "5.00", "5.10", "1", expiry - 100)];
    let rows = Rc::new(RefCell::new(Vec::new()));
    let observed = rows.clone();
    let cache_ref = engine.kernel().cache.clone();
    engine.set_replay_observer(Some(Box::new(move || {
        let cache = cache_ref.borrow();
        observed.borrow_mut().push(
            cache
                .positions_refs(None, Some(&future), None, None, None)
                .len(),
        );
    })));

    let mut start = None;

    if streaming {
        engine
            .add_data(std::mem::take(&mut data), None, true, true)
            .unwrap();
        let boundary = (expiry - 1).into();
        engine.run(None, Some(boundary), None, true).unwrap();
        engine.clear_data();
        start = Some(boundary);
    }

    if mark_first {
        data.extend([mark, terminal]);
    } else {
        data.extend([terminal, mark]);
    }
    engine.add_data(data, None, true, true).unwrap();
    engine
        .run(start, Some((received + 1).into()), None, streaming)
        .unwrap();
    if streaming {
        engine.end().unwrap();
    }

    let cache = engine.kernel().cache.borrow();
    let positions = cache.positions_refs(None, Some(&future), None, None, None);

    if offset > 0 {
        assert_eq!(*rows.borrow(), vec![0, 1, 1]);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].ts_opened, received);
        assert_eq!(positions[0].ts_closed, Some(terminal_ts.into()));
        assert_eq!(positions[0].avg_px_open, dec!(150));
        assert!(!cache.has_positions_open(None, Some(&id), None, None, None));
    } else {
        assert_eq!(*rows.borrow(), vec![0, 0, 0]);
        assert!(positions.is_empty());
        assert!(cache.has_positions_open(None, Some(&id), None, None, None));
    }
}

#[rstest]
#[case::settlement_only("140.00", "160.00", dec!(150))]
#[case::last_trade_only("160.00", "140.00", dec!(155))]
fn test_futures_option_exercise_mixed_sources(
    #[case] last: &str,
    #[case] settlement: &str,
    #[case] delivery_price: Decimal,
    #[values("FUTURE.SIM", "FUTURE.CME")] symbol: &str,
) {
    let future = InstrumentId::from(symbol);
    let (mut engine, first_id) = prepare_futures_option(OptionKind::Call, future, true);
    let expiry = CALL_OPTION_EXPIRATION;
    let Some(InstrumentAny::OptionContract(mut other)) = engine
        .kernel()
        .cache
        .borrow()
        .instrument(&first_id)
        .cloned()
    else {
        unreachable!();
    };
    let other_id = InstrumentId::from("CALL155.SIM");
    other.id = other_id;
    other.raw_symbol = other_id.symbol;
    other.strike_price = Price::from("155.00");
    engine.add_instrument(&other.into()).unwrap();
    let mut strategy = OpenOptionOnQuote::new(other_id, Quantity::from(1));
    strategy.core = StrategyCore::new(StrategyConfig {
        strategy_id: Some(StrategyId::from("SECOND-CALL-002")),
        order_id_tag: Some("002".to_string()),
        ..Default::default()
    });
    engine.add_strategy(strategy).unwrap();

    let received = expiry + 10;
    let data = vec![
        quote_with_size(first_id, "5.00", "5.10", "1", expiry - 100),
        quote_with_size(other_id, "3.00", "3.10", "1", expiry - 90),
        trade(future, last, "1", expiry - 50),
        Data::InstrumentClose(InstrumentClose::new(
            future,
            Price::from(settlement),
            InstrumentCloseType::Settlement,
            expiry.into(),
            received.into(),
        )),
    ];
    engine.add_data(data, None, true, true).unwrap();
    engine.run(None, None, None, false).unwrap();

    let cache = engine.kernel().cache.borrow();
    for (id, expected) in [(first_id, received), (other_id, expiry)] {
        let options = cache.positions_closed_refs(None, Some(&id), None, None, None);
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].ts_closed, Some(expected.into()));
    }
    let delivered = cache.positions_refs(None, Some(&future), None, None, None);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].quantity, Quantity::from(1));
    assert_eq!(delivered[0].avg_px_open, delivery_price);
    assert_eq!(
        delivered[0].ts_opened,
        if delivery_price == dec!(150) {
            received
        } else {
            expiry
        }
    );
}

#[rstest]
fn test_option_expiry_rejects_futures_delivery_to_cash_account() {
    let underlying = InstrumentAny::FuturesContract(futures_contract_es(
        Some(UnixNanos::default()),
        Some(3_000_000_000.into()),
    ));
    let (engine, option_id, underlying_id) = run_call_option_expiry_timer(
        "160.00",
        2_000_001_000.into(),
        AccountType::Cash,
        OmsType::Netting,
        &underlying,
    );

    let cache = engine.kernel().cache.borrow();
    let open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].quantity, Quantity::from(1));
    assert!(
        cache
            .positions(None, Some(&underlying_id), None, None, None)
            .is_empty()
    );
    assert_eq!(cache.orders(None, None, None, None, None).len(), 1);
    assert_eq!(
        account_total(&engine, "OPRA", Currency::USD()),
        Some(Money::from("999490 USD"))
    );
}

#[rstest]
fn test_option_expiry_timer_runs_when_end_equals_expiration() {
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let (engine, option_id, underlying_id) = run_call_option_expiry_timer(
        "140.00",
        expiration_ns,
        AccountType::Margin,
        OmsType::Netting,
        &option_underlying_equity(Venue::from("IB")),
    );

    let cache_rc = engine.kernel().cache();
    let cache = cache_rc.borrow();
    let option_open = cache.positions_open(None, Some(&option_id), None, None, None);
    assert!(
        option_open.is_empty(),
        "expected option position to close at exact backtest end, found {}",
        option_open.len(),
    );

    let option_closed = cache.positions_closed(None, Some(&option_id), None, None, None);
    assert_eq!(option_closed.len(), 1);

    let underlying_open = cache.positions_open(None, Some(&underlying_id), None, None, None);
    assert!(
        underlying_open.is_empty(),
        "expected no underlying position for OTM expiry, found {}",
        underlying_open.len(),
    );
}

#[rstest]
fn test_instruments_with_same_expiration_share_expiry_timer() {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let option = option_contract(venue, expiration_ns);
    let mut other_option = option_contract(venue, expiration_ns);
    if let InstrumentAny::OptionContract(option) = &mut other_option {
        option.id = InstrumentId::from(format!("AAPL240315C00155000.{venue}").as_str());
        option.raw_symbol = Symbol::from("AAPL240315C00155000");
        option.strike_price = Price::from("155.00");
    }

    engine.add_instrument(&option).unwrap();
    engine.add_instrument(&other_option).unwrap();

    let expiry_timer_names: Vec<String> = engine
        .kernel()
        .clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("INSTRUMENT-EXPIRATION:"))
        .map(ToString::to_string)
        .collect();

    assert_eq!(
        expiry_timer_names,
        vec![format!("INSTRUMENT-EXPIRATION:{venue}:{expiration_ns}")],
    );
}

#[rstest]
fn test_add_instrument_with_changed_expiration_is_rejected() {
    let venue = Venue::from("OPRA");
    let original_expiration_ns = UnixNanos::from(2_000_000_000_u64);
    let updated_expiration_ns = UnixNanos::from(3_000_000_000_u64);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let option = option_contract(venue, original_expiration_ns);
    let updated_option = option_contract(venue, updated_expiration_ns);

    engine.add_instrument(&option).unwrap();
    let result = engine.add_instrument(&updated_option);
    engine.add_instrument(&option).unwrap();

    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "Instrument {} is already registered with a different definition",
            option.id()
        )
    );
    let expiry_timer_names: Vec<String> = engine
        .kernel()
        .clock
        .borrow()
        .timer_names()
        .into_iter()
        .filter(|name| name.starts_with("INSTRUMENT-EXPIRATION:"))
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        expiry_timer_names,
        vec![format!(
            "INSTRUMENT-EXPIRATION:{venue}:{original_expiration_ns}"
        )],
    );
    let cached_expiration_ns = engine
        .kernel()
        .cache
        .borrow()
        .instrument(&option.id())
        .unwrap()
        .expiration_ns();
    assert_eq!(cached_expiration_ns, Some(original_expiration_ns));
}

const CALL_OPTION_EXPIRATION: u64 = 2_000_000_000;

fn run_call_option_expiry_timer(
    underlying_price: &str,
    end_ns: UnixNanos,
    account_type: AccountType,
    oms_type: OmsType,
    underlying: &InstrumentAny,
) -> (BacktestEngine, InstrumentId, InstrumentId) {
    let (mut engine, option_id, underlying_id) = prepare_call_option_expiry_timer(
        underlying_price,
        account_type,
        oms_type,
        underlying,
        oms_type == OmsType::Hedging,
    );
    engine
        .run(
            Some((CALL_OPTION_EXPIRATION - 3_000).into()),
            Some(end_ns),
            None,
            false,
        )
        .unwrap();
    (engine, option_id, underlying_id)
}

fn prepare_call_option_expiry_timer(
    underlying_price: &str,
    account_type: AccountType,
    oms_type: OmsType,
    underlying: &InstrumentAny,
    seed_netting_position: bool,
) -> (BacktestEngine, InstrumentId, InstrumentId) {
    let venue = Venue::from("OPRA");
    let expiration_ns = UnixNanos::from(CALL_OPTION_EXPIRATION);
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(venue)
                .oms_type(oms_type)
                .account_type(account_type)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();

    let underlying_venue = underlying.id().venue;
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(underlying_venue)
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1_000_000 USD")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    let decoy = option_underlying_equity(venue);
    let underlying_id = underlying.id();

    let InstrumentAny::OptionContract(mut option) = option_contract(venue, expiration_ns) else {
        unreachable!();
    };

    option.underlying_instrument_id = Some(underlying_id);
    let option_id = option.id;
    engine.add_instrument(underlying).unwrap();
    engine.add_instrument(&decoy).unwrap();
    engine.add_instrument(&option.into()).unwrap();
    let strategy = OpenOptionOnQuote::new(option_id, Quantity::from(1));
    if seed_netting_position {
        let strategy_id = strategy.strategy_id().unwrap();
        let position_id = PositionId::from(format!("{underlying_id}-{strategy_id}").as_str());

        let position = Position::new(
            underlying,
            OrderFilled::new(
                engine.trader_id(),
                strategy_id,
                underlying_id,
                ClientOrderId::from("UNDERLYING-NETTING"),
                "UNDERLYING-NETTING".into(),
                AccountId::from(format!("{underlying_venue}-001").as_str()),
                TradeId::from("UNDERLYING-NETTING"),
                OrderSide::Buy,
                OrderType::Market,
                Quantity::from(25),
                Price::from("155.00"),
                Currency::USD(),
                LiquiditySide::Taker,
                UUID4::new(),
                0.into(),
                0.into(),
                false,
                Some(position_id),
                Some(Money::from("0 USD")),
                None,
                None,
            ),
        );

        engine
            .kernel()
            .cache
            .borrow_mut()
            .add_position_without_order(&position, OmsType::Netting)
            .unwrap();
    }

    engine.add_strategy(strategy).unwrap();

    let data = vec![
        quote_with_size(
            option_id,
            "5.00",
            "5.10",
            "1",
            expiration_ns.as_u64() - 2_000,
        ),
        trade(decoy.id(), "145.00", "100", expiration_ns.as_u64() - 1_500),
        trade(
            underlying_id,
            underlying_price,
            "100",
            expiration_ns.as_u64() - 1_000,
        ),
    ];
    engine.add_data(data, None, true, true).unwrap();

    (engine, option_id, underlying_id)
}
