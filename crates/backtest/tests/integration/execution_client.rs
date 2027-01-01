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

use std::{cell::RefCell, rc::Rc};

use nautilus_backtest::{
    config::SimulatedVenueConfig, exchange::SimulatedExchange,
    execution_client::BacktestExecutionClient,
};
use nautilus_common::{
    cache::Cache,
    clients::ExecutionClient,
    clock::{Clock, VirtualClock},
    messages::execution::{QueryAccount, QueryOrder},
};
use nautilus_core::{DurationNanos, UUID4, UnixNanos};
use nautilus_execution::models::{
    fee::{FeeModelAny, MakerTakerFeeModel},
    latency::{LatencyModelHandle, StaticLatencyModel},
};
use nautilus_model::{
    enums::{AccountType, BookType, OmsType},
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId, Venue},
    stubs::TestDefault,
    types::{Currency, Money},
};
use rstest::rstest;

fn setup_client_with_latency() -> (BacktestExecutionClient, Rc<RefCell<SimulatedExchange>>) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));

    let latency_model = StaticLatencyModel::new(
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
        DurationNanos::default(),
    );

    let config = SimulatedVenueConfig::builder()
        .venue(Venue::new("SIM"))
        .oms_type(OmsType::Netting)
        .account_type(AccountType::Margin)
        .book_type(BookType::L2_MBP)
        .starting_balances(vec![Money::new(1_000.0, Currency::USD())])
        .latency_model(LatencyModelHandle::new(latency_model))
        .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
        .build()
        .unwrap();

    let exchange = Rc::new(RefCell::new(
        SimulatedExchange::new(config, cache.clone(), clock.clone()).unwrap(),
    ));

    let client = BacktestExecutionClient::new(
        TraderId::test_default(),
        AccountId::test_default(),
        &exchange,
        cache,
        clock,
        None,
        None,
    );

    (client, exchange)
}

fn query_order() -> QueryOrder {
    QueryOrder::new(
        TraderId::test_default(),
        None,
        StrategyId::test_default(),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-001"),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

fn query_account() -> QueryAccount {
    QueryAccount::new(
        TraderId::test_default(),
        None,
        AccountId::test_default(),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
        None,
    )
}

#[rstest]
fn test_new_holds_weak_reference_to_source_exchange() {
    let (client, exchange) = setup_client_with_latency();

    // The client must not co-own the exchange, otherwise the exchange owning the
    // client closes an unbreakable cycle.
    assert_eq!(Rc::strong_count(&exchange), 1);
    assert_eq!(Rc::weak_count(&exchange), 1);

    let weak = Rc::downgrade(&exchange);
    drop(exchange);
    assert!(weak.upgrade().is_none());
    drop(client);
}

#[rstest]
fn test_query_order_is_not_forwarded_to_exchange() {
    let (client, exchange) = setup_client_with_latency();

    // Hold an immutable exchange borrow across the call: if the client
    // forwards, send()'s `exchange.borrow_mut()` panics here.
    let exchange_ref = exchange.borrow();
    let result = client.query_order(query_order());

    assert!(result.is_ok());
    assert_eq!(exchange_ref.max_inflight_command_ts(), None);
}

#[rstest]
fn test_query_account_is_not_forwarded_to_exchange() {
    let (client, exchange) = setup_client_with_latency();

    // Hold an immutable exchange borrow across the call so any forwarding
    // attempt panics before the exchange-side guard can mask it.
    let exchange_ref = exchange.borrow();
    let result = client.query_account(query_account());

    assert!(result.is_ok());
    assert_eq!(exchange_ref.max_inflight_command_ts(), None);
}
