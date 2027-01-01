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

//! Portfolio returns of a spot account whose equity is split over cash and a purchased asset.

use std::{collections::BTreeMap, fmt::Debug};

use nautilus_backtest::{
    config::{BacktestEngineConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
};
use nautilus_common::actor::DataActor;
use nautilus_core::{UnixNanos, approx_eq, datetime::NANOSECONDS_IN_DAY};
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::{Data, TradeTick},
    enums::{AccountType, AggressorSide, BookType, OmsType, OrderSide},
    identifiers::{InstrumentId, StrategyId, TradeId},
    instruments::{InstrumentAny, stubs::currency_pair_btcusdt},
    types::{Money, Price, Quantity},
};
use nautilus_trading::{Strategy, StrategyConfig, StrategyCore, nautilus_strategy};
use rstest::rstest;

// 2024-01-01T00:00:00Z
const START_NS: u64 = 1_704_067_200_000_000_000;

// One trade print at noon each day: buy 1 BTC on day 1, sell it on day 4
const PRICES: [f64; 7] = [
    40_000.0, 41_000.0, 43_050.0, 38_950.0, 45_000.0, 47_000.0, 44_000.0,
];
const BUY_DAY: usize = 1;
const SELL_DAY: usize = 4;

struct BuyThenSell {
    core: StrategyCore,
    instrument_id: InstrumentId,
    day: usize,
}

nautilus_strategy!(BuyThenSell);

impl Debug for BuyThenSell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BuyThenSell)).finish()
    }
}

impl DataActor for BuyThenSell {
    fn on_start(&mut self) -> anyhow::Result<()> {
        self.subscribe_trades(self.instrument_id, None, None);
        Ok(())
    }

    fn on_trade(&mut self, _trade: &TradeTick) -> anyhow::Result<()> {
        let side = match self.day {
            BUY_DAY => Some(OrderSide::Buy),
            SELL_DAY => Some(OrderSide::Sell),
            _ => None,
        };
        self.day += 1;

        if let Some(side) = side {
            let instrument_id = self.instrument_id;
            let order = self
                .order()
                .market()
                .instrument_id(instrument_id)
                .order_side(side)
                .quantity(Quantity::from("1.000000"))
                .call();
            self.submit_order(order, None, None, None)?;
        }

        Ok(())
    }
}

#[rstest]
#[case::spot(AccountType::Cash)]
#[case::margin(AccountType::Margin)]
fn test_portfolio_returns_follow_account_equity(#[case] account_type: AccountType) {
    let instrument = currency_pair_btcusdt();
    let instrument_id = instrument.id;
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(instrument_id.venue)
                .oms_type(OmsType::Netting)
                .account_type(account_type)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("100_000 USDT")])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine
        .add_instrument(&InstrumentAny::CurrencyPair(instrument))
        .unwrap();
    let day_start = |day: usize| START_NS + day as u64 * NANOSECONDS_IN_DAY;
    let trades = PRICES
        .iter()
        .enumerate()
        .map(|(day, price)| {
            let ts = UnixNanos::from(day_start(day) + NANOSECONDS_IN_DAY / 2);
            Data::Trade(TradeTick::new(
                instrument_id,
                Price::new(*price, 2),
                Quantity::from("100.000000"),
                AggressorSide::Buy,
                TradeId::from(day.to_string().as_str()),
                ts,
                ts,
            ))
        })
        .collect();
    engine.add_data(trades, None, true, true).unwrap();
    engine
        .add_strategy(BuyThenSell {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("SPOT-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            instrument_id,
            day: 0,
        })
        .unwrap();

    engine.run(None, None, None, false).unwrap();
    let result = engine.get_result();
    engine.dispose();

    // Equity calculated separately from the balances and prices
    let mut cash = 100_000.0;
    let mut btc = 0.0;
    let mut previous = cash;
    let mut expected = BTreeMap::new();

    for (day, price) in PRICES.iter().enumerate() {
        match day {
            BUY_DAY => {
                cash -= price;
                btc += 1.0;
            }
            SELL_DAY => {
                cash += price;
                btc -= 1.0;
            }
            _ => {}
        }
        let equity = cash + btc * price;
        expected.insert(UnixNanos::from(day_start(day)), equity / previous - 1.0);
        previous = equity;
    }

    assert_eq!(result.total_positions, 1);
    assert_eq!(
        result.returns_series.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
    );

    for (day, value) in &expected {
        assert!(
            approx_eq!(f64, result.returns_series[day], *value, epsilon = 1e-9),
            "{day}: {} != {value}",
            result.returns_series[day],
        );
    }
}
