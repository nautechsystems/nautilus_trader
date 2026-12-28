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

use nautilus_common::messages::{
    data::DataCommand,
    defi::{DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand, RequestPoolSnapshot},
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_data::client::DataClientAdapter;
use nautilus_model::{
    defi::Blockchain,
    identifiers::{ClientId, InstrumentId},
};
use rstest::rstest;

use crate::common::defi::{DefiClientControls, DefiShape, RecordingDefiClient, test_instrument_id};

fn is_tracked(
    shape: DefiShape,
    adapter: &DataClientAdapter,
    chain: Blockchain,
    instrument_id: InstrumentId,
) -> bool {
    match shape {
        DefiShape::Blocks => adapter.subscriptions_blocks.contains(&chain),
        DefiShape::Pool => adapter.subscriptions_pools.contains(&instrument_id),
        DefiShape::PoolSwaps => adapter.subscriptions_pool_swaps.contains(&instrument_id),
        DefiShape::PoolLiquidityUpdates => adapter
            .subscriptions_pool_liquidity_updates
            .contains(&instrument_id),
        DefiShape::PoolFeeCollects => adapter
            .subscriptions_pool_fee_collects
            .contains(&instrument_id),
        DefiShape::PoolFlashEvents => adapter.subscriptions_pool_flash.contains(&instrument_id),
    }
}

fn assert_unsubscribe_command_eq(
    actual: &DefiUnsubscribeCommand,
    expected: &DefiUnsubscribeCommand,
    expected_params: Option<&Params>,
) {
    match (actual, expected) {
        (DefiUnsubscribeCommand::Blocks(a), DefiUnsubscribeCommand::Blocks(e)) => {
            assert_eq!(a.chain, e.chain);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params.as_ref(), expected_params);
        }
        (DefiUnsubscribeCommand::Pool(a), DefiUnsubscribeCommand::Pool(e)) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params.as_ref(), expected_params);
        }
        (DefiUnsubscribeCommand::PoolSwaps(a), DefiUnsubscribeCommand::PoolSwaps(e)) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params.as_ref(), expected_params);
        }
        (
            DefiUnsubscribeCommand::PoolLiquidityUpdates(a),
            DefiUnsubscribeCommand::PoolLiquidityUpdates(e),
        ) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params.as_ref(), expected_params);
        }
        (
            DefiUnsubscribeCommand::PoolFeeCollects(a),
            DefiUnsubscribeCommand::PoolFeeCollects(e),
        ) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params.as_ref(), expected_params);
        }
        (
            DefiUnsubscribeCommand::PoolFlashEvents(a),
            DefiUnsubscribeCommand::PoolFlashEvents(e),
        ) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params.as_ref(), expected_params);
        }
        _ => panic!(
            "mismatched DefiUnsubscribeCommand variants: actual={actual:?}, expected={expected:?}"
        ),
    }
}

fn assert_subscribe_command_eq(actual: &DefiSubscribeCommand, expected: &DefiSubscribeCommand) {
    match (actual, expected) {
        (DefiSubscribeCommand::Blocks(a), DefiSubscribeCommand::Blocks(e)) => {
            assert_eq!(a.chain, e.chain);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params, e.params);
        }
        (DefiSubscribeCommand::Pool(a), DefiSubscribeCommand::Pool(e)) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params, e.params);
        }
        (DefiSubscribeCommand::PoolSwaps(a), DefiSubscribeCommand::PoolSwaps(e)) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params, e.params);
        }
        (
            DefiSubscribeCommand::PoolLiquidityUpdates(a),
            DefiSubscribeCommand::PoolLiquidityUpdates(e),
        ) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params, e.params);
        }
        (DefiSubscribeCommand::PoolFeeCollects(a), DefiSubscribeCommand::PoolFeeCollects(e)) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params, e.params);
        }
        (DefiSubscribeCommand::PoolFlashEvents(a), DefiSubscribeCommand::PoolFlashEvents(e)) => {
            assert_eq!(a.instrument_id, e.instrument_id);
            assert_eq!(a.client_id, e.client_id);
            assert_eq!(a.command_id, e.command_id);
            assert_eq!(a.ts_init, e.ts_init);
            assert_eq!(a.params, e.params);
        }
        _ => panic!(
            "mismatched DefiSubscribeCommand variants: actual={actual:?}, expected={expected:?}"
        ),
    }
}

fn assert_snapshot_request_eq(actual: &RequestPoolSnapshot, expected: &RequestPoolSnapshot) {
    assert_eq!(actual.instrument_id, expected.instrument_id);
    assert_eq!(actual.client_id, expected.client_id);
    assert_eq!(actual.request_id, expected.request_id);
    assert_eq!(actual.ts_init, expected.ts_init);
    assert_eq!(actual.params, expected.params);
}

struct AdapterFixture {
    adapter: DataClientAdapter,
    client_id: ClientId,
    controls: DefiClientControls,
}

impl AdapterFixture {
    fn new() -> Self {
        let client_id = ClientId::from("DEFI-ADAPTER");
        let (client, controls) = RecordingDefiClient::new(client_id);
        let adapter = DataClientAdapter::new(client_id, None, false, false, Box::new(client));

        Self {
            adapter,
            client_id,
            controls,
        }
    }
}

#[rstest]
#[case::blocks(DefiShape::Blocks)]
#[case::pool(DefiShape::Pool)]
#[case::pool_swaps(DefiShape::PoolSwaps)]
#[case::pool_liquidity_updates(DefiShape::PoolLiquidityUpdates)]
#[case::pool_fee_collects(DefiShape::PoolFeeCollects)]
#[case::pool_flash_events(DefiShape::PoolFlashEvents)]
fn test_execute_defi_subscribe_and_unsubscribe_all_shapes(#[case] shape: DefiShape) {
    let mut fixture = AdapterFixture::new();
    let chain = Blockchain::Ethereum;
    let instrument_id = test_instrument_id();
    let first_params = Params::new([("owner".to_string(), serde_json::json!(1))].into());

    let first_sub = shape.subscribe(
        chain,
        instrument_id,
        fixture.client_id,
        Some(first_params.clone()),
    );
    fixture.adapter.execute_defi_subscribe(first_sub.clone());

    // Replaying the first command must not add an owner
    fixture.adapter.execute_defi_subscribe(first_sub.clone());
    fixture.adapter.execute_defi_subscribe(shape.subscribe(
        chain,
        instrument_id,
        fixture.client_id,
        None,
    ));

    assert!(is_tracked(shape, &fixture.adapter, chain, instrument_id));
    assert_eq!(fixture.controls.commands.borrow().len(), 1);

    // First release keeps the underlying subscription active
    fixture.adapter.execute_defi_unsubscribe(&shape.unsubscribe(
        chain,
        instrument_id,
        fixture.client_id,
        UnixNanos::from(2),
    ));
    assert!(is_tracked(shape, &fixture.adapter, chain, instrument_id));
    assert_eq!(fixture.controls.commands.borrow().len(), 1);

    // Final release forwards unsubscribe carrying the first owner's params
    let final_unsub =
        shape.unsubscribe(chain, instrument_id, fixture.client_id, UnixNanos::from(3));
    fixture.adapter.execute_defi_unsubscribe(&final_unsub);
    assert!(!is_tracked(shape, &fixture.adapter, chain, instrument_id));

    // Releasing again after the final owner reaches no client
    fixture.adapter.execute_defi_unsubscribe(&final_unsub);
    let recorded = fixture.controls.commands.borrow();

    let [
        DataCommand::DefiSubscribe(sub),
        DataCommand::DefiUnsubscribe(unsub),
    ] = recorded.as_slice()
    else {
        panic!("expected one DefiSubscribe and one DefiUnsubscribe, was {recorded:?}");
    };

    assert_subscribe_command_eq(sub, &first_sub);
    assert_unsubscribe_command_eq(unsub, &final_unsub, Some(&first_params));
}

#[rstest]
#[case::blocks(DefiShape::Blocks)]
#[case::pool(DefiShape::Pool)]
#[case::pool_swaps(DefiShape::PoolSwaps)]
#[case::pool_liquidity_updates(DefiShape::PoolLiquidityUpdates)]
#[case::pool_fee_collects(DefiShape::PoolFeeCollects)]
#[case::pool_flash_events(DefiShape::PoolFlashEvents)]
fn test_execute_defi_unsubscribe_untracked_is_noop_all_shapes(#[case] shape: DefiShape) {
    let mut fixture = AdapterFixture::new();
    let chain = Blockchain::Ethereum;
    let instrument_id = test_instrument_id();

    fixture.adapter.execute_defi_unsubscribe(&shape.unsubscribe(
        chain,
        instrument_id,
        fixture.client_id,
        UnixNanos::from(1),
    ));

    assert!(!is_tracked(shape, &fixture.adapter, chain, instrument_id));
    assert!(fixture.controls.commands.borrow().is_empty());
}

#[rstest]
#[case::blocks(DefiShape::Blocks)]
#[case::pool(DefiShape::Pool)]
#[case::pool_swaps(DefiShape::PoolSwaps)]
#[case::pool_liquidity_updates(DefiShape::PoolLiquidityUpdates)]
#[case::pool_fee_collects(DefiShape::PoolFeeCollects)]
#[case::pool_flash_events(DefiShape::PoolFlashEvents)]
fn test_execute_defi_subscribe_failure_does_not_track_all_shapes(#[case] shape: DefiShape) {
    let mut fixture = AdapterFixture::new();
    let chain = Blockchain::Ethereum;
    let instrument_id = test_instrument_id();

    fixture.controls.fail_subscribe.set(true);
    fixture.adapter.execute_defi_subscribe(shape.subscribe(
        chain,
        instrument_id,
        fixture.client_id,
        None,
    ));
    assert!(!is_tracked(shape, &fixture.adapter, chain, instrument_id));
    assert!(fixture.controls.commands.borrow().is_empty());

    fixture.controls.fail_subscribe.set(false);
    let retry_sub = shape.subscribe(chain, instrument_id, fixture.client_id, None);
    fixture.adapter.execute_defi_subscribe(retry_sub.clone());
    assert!(is_tracked(shape, &fixture.adapter, chain, instrument_id));
    assert_eq!(fixture.controls.commands.borrow().len(), 1);

    // Single release must clear tracking, proving the failed attempt retained no owner
    let release = shape.unsubscribe(chain, instrument_id, fixture.client_id, UnixNanos::from(2));
    fixture.adapter.execute_defi_unsubscribe(&release);
    assert!(!is_tracked(shape, &fixture.adapter, chain, instrument_id));

    let recorded = fixture.controls.commands.borrow();

    let [
        DataCommand::DefiSubscribe(sub),
        DataCommand::DefiUnsubscribe(unsub),
    ] = recorded.as_slice()
    else {
        panic!("expected one DefiSubscribe and one DefiUnsubscribe, was {recorded:?}");
    };

    assert_subscribe_command_eq(sub, &retry_sub);
    assert_unsubscribe_command_eq(unsub, &release, None);
}

#[rstest]
#[case::blocks(DefiShape::Blocks)]
#[case::pool(DefiShape::Pool)]
#[case::pool_swaps(DefiShape::PoolSwaps)]
#[case::pool_liquidity_updates(DefiShape::PoolLiquidityUpdates)]
#[case::pool_fee_collects(DefiShape::PoolFeeCollects)]
#[case::pool_flash_events(DefiShape::PoolFlashEvents)]
fn test_execute_defi_unsubscribe_failure_preserves_tracking_until_retry_all_shapes(
    #[case] shape: DefiShape,
    #[values(false, true)] reacquire: bool,
) {
    let mut fixture = AdapterFixture::new();
    let chain = Blockchain::Ethereum;
    let instrument_id = test_instrument_id();
    let params = Params::new([("route".to_string(), serde_json::json!(9))].into());

    fixture.adapter.execute_defi_subscribe(shape.subscribe(
        chain,
        instrument_id,
        fixture.client_id,
        Some(params.clone()),
    ));
    fixture.controls.commands.borrow_mut().clear();

    fixture.controls.fail_unsubscribe.set(true);
    fixture.adapter.execute_defi_unsubscribe(&shape.unsubscribe(
        chain,
        instrument_id,
        fixture.client_id,
        UnixNanos::from(2),
    ));
    assert!(is_tracked(shape, &fixture.adapter, chain, instrument_id));
    assert!(fixture.controls.commands.borrow().is_empty());

    fixture.controls.fail_unsubscribe.set(false);

    if reacquire {
        fixture.adapter.execute_defi_subscribe(shape.subscribe(
            chain,
            instrument_id,
            fixture.client_id,
            None,
        ));
        assert!(fixture.controls.commands.borrow().is_empty());
    }

    let retry_unsub =
        shape.unsubscribe(chain, instrument_id, fixture.client_id, UnixNanos::from(3));
    fixture.adapter.execute_defi_unsubscribe(&retry_unsub);
    assert!(!is_tracked(shape, &fixture.adapter, chain, instrument_id));
    let recorded = fixture.controls.commands.borrow();
    assert_eq!(recorded.len(), 1);

    let DataCommand::DefiUnsubscribe(unsub) = &recorded[0] else {
        panic!("expected DefiUnsubscribe, was {:?}", recorded[0]);
    };

    assert_unsubscribe_command_eq(unsub, &retry_unsub, Some(&params));
}

#[rstest]
fn test_execute_defi_request_and_request_pool_snapshot_success_and_error() {
    let fixture = AdapterFixture::new();
    let instrument_id_1 = test_instrument_id();
    let instrument_id_2 = InstrumentId::from("WBTC/USDC.UNISWAPV3");
    let params_1 = Params::new([("source".to_string(), serde_json::json!("execute"))].into());
    let params_2 = Params::new([("source".to_string(), serde_json::json!("direct"))].into());

    let req1 = RequestPoolSnapshot::new(
        instrument_id_1,
        Some(fixture.client_id),
        UUID4::new(),
        UnixNanos::from(10),
        Some(params_1),
    );

    fixture
        .adapter
        .execute_defi_request(DefiRequestCommand::PoolSnapshot(req1.clone()))
        .unwrap();

    let req2 = RequestPoolSnapshot::new(
        instrument_id_2,
        Some(ClientId::from("DEFI-ALT")),
        UUID4::new(),
        UnixNanos::from(20),
        Some(params_2),
    );

    fixture.adapter.request_pool_snapshot(req2.clone()).unwrap();

    {
        let recorded = fixture.controls.commands.borrow();

        let [
            DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(actual1)),
            DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(actual2)),
        ] = recorded.as_slice()
        else {
            panic!("expected two PoolSnapshot requests, was {recorded:?}");
        };

        assert_snapshot_request_eq(actual1, &req1);
        assert_snapshot_request_eq(actual2, &req2);
    }

    fixture.controls.fail_request.set(true);
    let err1 = fixture
        .adapter
        .execute_defi_request(DefiRequestCommand::PoolSnapshot(RequestPoolSnapshot::new(
            instrument_id_1,
            Some(fixture.client_id),
            UUID4::new(),
            UnixNanos::from(30),
            None,
        )))
        .unwrap_err();
    let err2 = fixture
        .adapter
        .request_pool_snapshot(RequestPoolSnapshot::new(
            instrument_id_2,
            Some(fixture.client_id),
            UUID4::new(),
            UnixNanos::from(40),
            None,
        ))
        .unwrap_err();
    assert!(
        err1.to_string()
            .contains("injected pool snapshot request failure")
    );
    assert!(
        err2.to_string()
            .contains("injected pool snapshot request failure")
    );
}
