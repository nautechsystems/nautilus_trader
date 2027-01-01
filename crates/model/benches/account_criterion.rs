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

//! Account calculations that the risk engine and portfolio run per order and per fill.

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    accounts::{Account, CashAccount, MarginAccount},
    enums::{AccountType, LiquiditySide, OrderSide, OrderType},
    events::{AccountState, OrderFilled},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, Symbol, TradeId, TraderId,
        VenueOrderId,
    },
    instruments::{CurrencyPair, Instrument, InstrumentAny},
    position::Position,
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

fn account_state(account_type: AccountType) -> AccountState {
    AccountState::new(
        AccountId::from("SIM-001"),
        account_type,
        vec![AccountBalance::new(
            Money::from("1000000 USD"),
            Money::from("0 USD"),
            Money::from("1000000 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        Some(Currency::USD()),
    )
}

fn instrument() -> InstrumentAny {
    CurrencyPair::builder()
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .raw_symbol(Symbol::from("AUD/USD"))
        .base_currency(Currency::AUD())
        .quote_currency(Currency::USD())
        .price_precision(5)
        .size_precision(0)
        .price_increment(Price::from("0.00001"))
        .size_increment(Quantity::from("1"))
        .margin_init(dec!(0.03))
        .margin_maint(dec!(0.03))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap()
        .into_any()
}

fn fill(instrument: &InstrumentAny, side: OrderSide, trade_id: &str, price: Price) -> OrderFilled {
    OrderFilled::new(
        TraderId::from("TRADER-001"),
        StrategyId::from("S-001"),
        instrument.id(),
        ClientOrderId::from("O-1"),
        VenueOrderId::from("1"),
        AccountId::from("SIM-001"),
        TradeId::from(trade_id),
        side,
        OrderType::Market,
        Quantity::from(100_000),
        price,
        Currency::USD(),
        LiquiditySide::Taker,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(PositionId::from("P-1")),
        None,
        None,
        None,
    )
}

fn bench_accounts(c: &mut Criterion) {
    let instrument = instrument();
    let quantity = Quantity::from(100_000);
    let price = Price::from("0.80000");
    let cash = CashAccount::new(account_state(AccountType::Cash), true, false);
    let mut margin = MarginAccount::new(account_state(AccountType::Margin), true);
    margin.set_default_leverage(Decimal::TEN);

    let open = fill(&instrument, OrderSide::Buy, "T-1", price);
    let close = fill(&instrument, OrderSide::Sell, "T-2", Price::from("0.80100"));
    let position = Position::new(&instrument, open);

    let lock = |side| {
        cash.calculate_balance_locked(
            black_box(&instrument),
            side,
            black_box(quantity),
            black_box(price),
            None,
        )
        .unwrap()
    };

    assert_eq!(lock(OrderSide::Buy), Money::from("80000 USD"));
    assert_eq!(lock(OrderSide::Sell), Money::from("100000 AUD"));

    c.bench_function("account/cash_balance_locked", |b| {
        b.iter(|| black_box(lock(black_box(OrderSide::Buy))));
    });

    let initial = || {
        margin
            .calculate_initial_margin(black_box(&instrument), black_box(quantity), price, None)
            .unwrap()
    };

    let maintenance = || {
        margin
            .calculate_maintenance_margin(black_box(&instrument), black_box(quantity), price, None)
            .unwrap()
    };

    assert_eq!(initial(), Money::from("240 USD"));
    assert_eq!(maintenance(), Money::from("240 USD"));

    c.bench_function("account/initial_margin", |b| b.iter(initial));
    c.bench_function("account/maintenance_margin", |b| b.iter(maintenance));

    // The portfolio passes a copy without history, so build it outside the timed section
    let position = position.clone_without_events();

    let pnls = |position: Position| {
        margin
            .calculate_pnls(black_box(&instrument), black_box(&close), Some(position))
            .unwrap()
    };

    assert_eq!(pnls(position.clone()), vec![Money::from("100 USD")]);
    c.bench_function("account/margin_pnls", |b| {
        b.iter_batched(|| position.clone(), pnls, BatchSize::SmallInput);
    });
}

criterion_group!(benches, bench_accounts);
criterion_main!(benches);
