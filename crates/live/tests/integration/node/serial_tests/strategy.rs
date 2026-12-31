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

use nautilus_common::messages::execution::SubmitOrder;
use nautilus_execution::engine::stubs::StubExecutionClient;

use super::*;

fn strategy_node() -> LiveNode {
    LiveNode::builder(TraderId::from("TESTER-001"), Environment::Sandbox)
        .unwrap()
        .with_reconciliation(false)
        .with_delay_post_stop_secs(0)
        .with_timeout_connection_secs(1)
        .build()
        .unwrap()
}

fn assert_external_order_claim(
    node: &LiveNode,
    instrument_id: InstrumentId,
    expected: Option<StrategyId>,
) {
    assert_eq!(
        node.exec_manager().get_external_order_claim(&instrument_id),
        expected
    );
    assert_eq!(
        node.kernel()
            .exec_engine
            .borrow()
            .get_external_order_claim(&instrument_id),
        expected
    );
}

#[rstest]
#[tokio::test]
async fn test_register_external_order_claims_is_visible_to_manager_and_engine(
    #[values(false, true)] running: bool,
) {
    let mut node = strategy_node();
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let strategy_id = StrategyId::from("CLAIMS-001");

    if running {
        node.start().await.unwrap();
        assert_eq!(node.state(), NodeState::Running);
    }

    node.register_external_order_claims(strategy_id, &[instrument_id])
        .unwrap();

    assert_external_order_claim(&node, instrument_id, Some(strategy_id));

    if running {
        node.stop().await.unwrap();
    }
}

#[rstest]
fn test_register_external_order_claims_conflicting_batch_leaves_new_claims_absent() {
    let node = strategy_node();
    let existing_instrument = InstrumentId::from("AUDUSD.SIM");

    let new_instruments = [
        InstrumentId::from("EURUSD.SIM"),
        InstrumentId::from("GBPUSD.SIM"),
    ];

    let existing_strategy_id = StrategyId::from("CLAIMS-001");
    let new_strategy_id = StrategyId::from("CLAIMS-002");
    node.register_external_order_claims(existing_strategy_id, &[existing_instrument])
        .unwrap();

    let result = node.register_external_order_claims(
        new_strategy_id,
        &[new_instruments[0], existing_instrument, new_instruments[1]],
    );

    assert_eq!(
        result.unwrap_err().to_string(),
        "External order claim for AUDUSD.SIM already exists for CLAIMS-001"
    );
    assert_external_order_claim(&node, existing_instrument, Some(existing_strategy_id));

    for instrument_id in new_instruments {
        assert_external_order_claim(&node, instrument_id, None);
    }
}

#[rstest]
fn test_deregister_external_order_claims_allows_successor_to_claim() {
    let node = strategy_node();

    let instruments = [
        InstrumentId::from("AUDUSD.SIM"),
        InstrumentId::from("EURUSD.SIM"),
    ];

    let first_strategy_id = StrategyId::from("CLAIMS-001");
    let successor_strategy_id = StrategyId::from("CLAIMS-002");
    node.deregister_external_order_claims(first_strategy_id)
        .unwrap();
    node.register_external_order_claims(first_strategy_id, &instruments)
        .unwrap();

    node.deregister_external_order_claims(first_strategy_id)
        .unwrap();

    for instrument_id in instruments {
        assert_external_order_claim(&node, instrument_id, None);
    }

    node.register_external_order_claims(successor_strategy_id, &instruments)
        .unwrap();
    node.deregister_external_order_claims(first_strategy_id)
        .unwrap();

    for instrument_id in instruments {
        assert_external_order_claim(&node, instrument_id, Some(successor_strategy_id));
    }
}

#[rstest]
fn test_add_strategy_rejects_duplicate_external_order_claim_without_overwriting() {
    let mut node = strategy_node();
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let strategy_id = StrategyId::from("CLAIMS-001");
    let duplicate_strategy_id = StrategyId::from("OTHER-002");

    node.add_strategy(TestStrategy::new(StrategyConfig {
        strategy_id: Some(strategy_id),
        external_order_instrument_ids: Some(vec![instrument_id]),
        ..Default::default()
    }))
    .unwrap();

    assert_external_order_claim(&node, instrument_id, Some(strategy_id));

    let result = node.add_strategy(TestStrategy::new(StrategyConfig {
        strategy_id: Some(duplicate_strategy_id),
        external_order_instrument_ids: Some(vec![instrument_id]),
        ..Default::default()
    }));

    assert_eq!(
        result.unwrap_err().to_string(),
        "External order claim for AUDUSD.SIM already exists for CLAIMS-001"
    );
    assert_external_order_claim(&node, instrument_id, Some(strategy_id));
}

#[rstest]
fn test_add_strategy_rejects_repeated_external_order_claim_without_registering() {
    let mut node = strategy_node();
    let instrument_id = InstrumentId::from("AUDUSD.SIM");
    let strategy_id = StrategyId::from("CLAIMS-001");

    let result = node.add_strategy(TestStrategy::new(StrategyConfig {
        strategy_id: Some(strategy_id),
        external_order_instrument_ids: Some(vec![instrument_id, instrument_id]),
        ..Default::default()
    }));

    assert_eq!(
        result.unwrap_err().to_string(),
        "External order claim for AUDUSD.SIM appears more than once for CLAIMS-001"
    );
    assert_external_order_claim(&node, instrument_id, None);
}

#[rstest]
fn test_add_strategy_failure_restores_external_order_claims() {
    let mut node = strategy_node();
    let existing_instrument_id = InstrumentId::from("AUDUSD.SIM");
    let configured_instrument_id = InstrumentId::from("EURUSD.SIM");
    let strategy_id = StrategyId::from("CLAIMS-001");
    node.register_external_order_claims(strategy_id, &[existing_instrument_id])
        .unwrap();

    let mut strategy = TestStrategy::new(StrategyConfig {
        strategy_id: Some(strategy_id),
        external_order_instrument_ids: Some(vec![configured_instrument_id]),
        ..Default::default()
    });

    strategy
        .core
        .register(
            node.trader_id(),
            node.kernel().clock(),
            node.kernel().cache.clone(),
            node.kernel().portfolio.clone(),
        )
        .unwrap();

    let result = node.add_strategy(strategy);

    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("already registered with trader")
    );
    assert_external_order_claim(&node, existing_instrument_id, Some(strategy_id));
    assert_external_order_claim(&node, configured_instrument_id, None);
}

#[rstest]
fn test_add_strategy_without_claims_or_oms_type_does_not_require_engine_borrow() {
    let mut node = strategy_node();
    let exec_engine = node.kernel().exec_engine.clone();
    let _engine_borrow = exec_engine.borrow_mut();

    node.add_strategy(TestStrategy::new(StrategyConfig {
        strategy_id: Some(StrategyId::from("NOCLAIMS-001")),
        ..Default::default()
    }))
    .unwrap();
}

#[rstest]
fn test_add_strategy_registers_configured_hedging_oms_type() {
    let mut node = strategy_node();
    let strategy_id = StrategyId::from("FUNDING_ARBITRAGE-001");

    node.add_strategy(TestStrategy::new(StrategyConfig {
        strategy_id: Some(strategy_id),
        oms_type: Some(OmsType::Hedging),
        ..Default::default()
    }))
    .unwrap();

    let instrument = crypto_perpetual_ethusdt();
    let instrument_id = instrument.id();
    let client_id = ClientId::from("STUB");

    node.kernel()
        .cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
        .unwrap();
    node.kernel()
        .exec_engine
        .borrow_mut()
        .register_client(Box::new(StubExecutionClient::new(
            client_id,
            AccountId::from("TEST-ACCOUNT"),
            instrument_id.venue,
            OmsType::Netting,
            None,
        )))
        .unwrap();

    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(node.trader_id())
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .quantity(Quantity::from("1.000"))
        .build();
    let position_id = PositionId::new("CUSTOM-POSITION-001");

    node.kernel()
        .cache
        .borrow_mut()
        .add_order(order.clone(), Some(position_id), Some(client_id), true)
        .unwrap();

    let submit_order = SubmitOrder::new(
        order.trader_id(),
        Some(client_id),
        strategy_id,
        instrument_id,
        order.client_order_id(),
        order.init_event().clone(),
        order.exec_algorithm_id(),
        Some(position_id),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    node.kernel()
        .exec_engine
        .borrow()
        .execute(TradingCommand::SubmitOrder(submit_order));

    let exec_engine = node.kernel().exec_engine.borrow();
    let cache = exec_engine.cache().borrow();
    let cached_order = cache
        .order(&order.client_order_id())
        .expect("Order should be cached");

    assert_eq!(cached_order.status(), OrderStatus::Initialized);
}
