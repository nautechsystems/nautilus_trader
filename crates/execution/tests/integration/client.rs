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

use async_trait::async_trait;
use futures::future::FutureExt;
use nautilus_common::{
    cache::{Cache, OrderLookupError},
    clients::ExecutionClient,
};
use nautilus_core::{Params, UnixNanos};
use nautilus_execution::{
    client::{ExecutionClientAdapter, core::ExecutionClientCore},
    engine::stubs::StubExecutionClient,
};
use nautilus_model::{
    accounts::AccountAny,
    enums::{AccountType, OmsType, OrderSide, OrderType},
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, OrderListId, TraderId, Venue},
    orders::{Order, OrderList, builder::OrderTestBuilder},
    reports::ExecutionMassStatus,
    types::{AccountBalance, Currency, MarginBalance, Price, Quantity},
};
use rstest::rstest;

struct MassStatusClient {
    stub: StubExecutionClient,
    mass_status: ExecutionMassStatus,
    lookbacks: Rc<RefCell<Vec<Option<u64>>>>,
}

impl MassStatusClient {
    fn new(mass_status: ExecutionMassStatus, lookbacks: Rc<RefCell<Vec<Option<u64>>>>) -> Self {
        let stub = StubExecutionClient::new(
            ClientId::from("SIM"),
            AccountId::from("SIM-001"),
            Venue::from("SIM"),
            OmsType::Netting,
            None,
        );

        Self {
            stub,
            mass_status,
            lookbacks,
        }
    }
}

#[async_trait(?Send)]
impl ExecutionClient for MassStatusClient {
    fn is_connected(&self) -> bool {
        self.stub.is_connected()
    }

    fn client_id(&self) -> ClientId {
        self.stub.client_id()
    }

    fn account_id(&self) -> AccountId {
        self.stub.account_id()
    }

    fn venue(&self) -> Venue {
        self.stub.venue()
    }

    fn oms_type(&self) -> OmsType {
        self.stub.oms_type()
    }

    fn get_account(&self) -> Option<AccountAny> {
        self.stub.get_account()
    }

    fn generate_account_state(
        &self,
        balances: Vec<AccountBalance>,
        margins: Vec<MarginBalance>,
        reported: bool,
        ts_event: UnixNanos,
        info: Option<Params>,
    ) -> anyhow::Result<()> {
        self.stub
            .generate_account_state(balances, margins, reported, ts_event, info)
    }

    fn start(&mut self) -> anyhow::Result<()> {
        self.stub.start()
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        self.stub.stop()
    }

    async fn generate_mass_status(
        &self,
        lookback_mins: Option<u64>,
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        self.lookbacks.borrow_mut().push(lookback_mins);

        Ok(Some(self.mass_status.clone()))
    }
}

#[rstest]
#[case::matching_identity("SIM", "SIM-001", "SIM", None)]
#[case::mismatched_client_id(
    "OTHER",
    "SIM-001",
    "SIM",
    Some("Execution mass status client ID OTHER did not match source client SIM")
)]
#[case::mismatched_account_id(
    "SIM",
    "OTHER-001",
    "SIM",
    Some("Execution mass status account ID OTHER-001 did not match source account SIM-001")
)]
#[case::mismatched_venue(
    "SIM",
    "SIM-001",
    "OTHER",
    Some("Execution mass status venue OTHER did not match source venue SIM")
)]
fn test_generate_mass_status_validates_identity_and_forwards_lookback(
    #[case] report_client_id: &str,
    #[case] report_account_id: &str,
    #[case] report_venue: &str,
    #[case] expected_error: Option<&str>,
    #[values(false, true)] startup: bool,
) {
    let mass_status = ExecutionMassStatus::new(
        ClientId::from(report_client_id),
        AccountId::from(report_account_id),
        Venue::from(report_venue),
        UnixNanos::from(42),
        None,
    );

    let lookbacks = Rc::new(RefCell::new(Vec::new()));
    let client = MassStatusClient::new(mass_status.clone(), Rc::clone(&lookbacks));
    let adapter = ExecutionClientAdapter::new(Box::new(client));

    let result = if startup {
        let scope = [InstrumentId::from("ETH-PERP.SIM")];
        adapter
            .generate_startup_mass_status(Some(23), &scope)
            .now_or_never()
    } else {
        adapter.generate_mass_status(Some(23)).now_or_never()
    }
    .expect("mass status stub should complete immediately");

    if let Some(expected_error) = expected_error {
        assert_eq!(result.unwrap_err().to_string(), expected_error);
    } else {
        assert_eq!(result.unwrap(), Some(mass_status));
    }

    assert_eq!(lookbacks.borrow().as_slice(), &[Some(23)]);
}

#[rstest]
fn test_get_orders_for_list_preserves_order_and_cached_fields() {
    let first = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::from("O-SECOND"))
        .instrument_id("AUD/USD.SIM".into())
        .side(OrderSide::Buy)
        .price(Price::from("0.65001"))
        .quantity(Quantity::from(17))
        .build();
    let second = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(ClientOrderId::from("O-FIRST"))
        .instrument_id("EUR/USD.SIM".into())
        .side(OrderSide::Sell)
        .price(Price::from("1.08002"))
        .quantity(Quantity::from(29))
        .build();
    let cache = Rc::new(RefCell::new(Cache::default()));
    for order in [&second, &first] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let core = core(cache);

    let list = OrderList::new(
        OrderListId::from("OL-001"),
        first.instrument_id(),
        first.strategy_id(),
        vec![first.client_order_id(), second.client_order_id()],
        UnixNanos::new(123),
    );

    let orders = core.get_orders_for_list(&list).unwrap();

    assert_eq!(orders.len(), 2);

    for (actual, expected) in orders.iter().zip([&first, &second]) {
        // OrderAny equality compares only client_order_id
        assert_eq!(actual.init_event(), expected.init_event());
        assert_eq!(actual.status(), expected.status());
        assert_eq!(actual.filled_qty(), expected.filled_qty());
    }
}

#[rstest]
#[case(0)]
#[case(1)]
fn test_get_orders_for_list_rejects_missing_member(#[case] missing_index: usize) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .client_order_id(ClientOrderId::from("O-PRESENT"))
        .instrument_id("AUD/USD.SIM".into())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(17))
        .build();
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let core = core(cache);
    let missing_id = ClientOrderId::from("O-MISSING");
    let mut ids = vec![order.client_order_id()];
    ids.insert(missing_index, missing_id);

    let list = OrderList::new(
        OrderListId::from("OL-001"),
        order.instrument_id(),
        order.strategy_id(),
        ids,
        UnixNanos::new(123),
    );

    let error = core.get_orders_for_list(&list).unwrap_err();

    assert_eq!(
        error.downcast_ref::<OrderLookupError>(),
        Some(&OrderLookupError::NotFound {
            client_order_id: missing_id
        }),
    );
    assert_eq!(
        core.get_order(&order.client_order_id())
            .unwrap()
            .init_event(),
        order.init_event()
    );
}

fn core(cache: Rc<RefCell<Cache>>) -> ExecutionClientCore {
    ExecutionClientCore::new(
        TraderId::from("TRADER-007"),
        ClientId::from("CLIENT-003"),
        Venue::from("SIM"),
        OmsType::Hedging,
        AccountId::from("SIM-009"),
        AccountType::Margin,
        Some(Currency::USD()),
        cache,
    )
}
