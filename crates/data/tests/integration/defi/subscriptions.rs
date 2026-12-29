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

use nautilus_common::{
    component::Component,
    messages::defi::{
        DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand, RequestPoolSnapshot,
        SubscribeBlocks, SubscribePool, SubscribePoolFeeCollects, SubscribePoolFlashEvents,
        SubscribePoolLiquidityUpdates, SubscribePoolSwaps, UnsubscribeBlocks, UnsubscribePoolSwaps,
    },
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::{client::DataClientAdapter, engine::config::DataEngineConfig};
use nautilus_model::{
    defi::Blockchain,
    identifiers::{ClientId, InstrumentId},
};
use rstest::rstest;

use super::{DefiFixture, PoolShape};
use crate::common::defi::RecordingDefiClient;

#[rstest]
#[case::first_subscriber_retires_first(0)]
#[case::second_subscriber_retires_first(1)]
fn test_shared_pool_demand_survives_until_final_owner_retires(
    #[case] first: usize,
    #[values(false, true)] stopped: bool,
) {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];
    fixture.subscribe(0, PoolShape::Swaps, client_id);

    if stopped {
        fixture.engine.borrow_mut().stop();
    }

    fixture.subscribe(1, PoolShape::Swaps, client_id);

    fixture.actors[first].dispose().unwrap();
    let applied_after_first = fixture.updater_applies_swap();
    let unsubscribes_after_first = fixture.unsubscribes(0);

    fixture.actors[1 - first].dispose().unwrap();
    let applied_after_final = fixture.updater_applies_swap();

    assert_eq!(fixture.subscribes(0), vec![PoolShape::Swaps]);
    assert!(applied_after_first);
    assert!(unsubscribes_after_first.is_empty());
    assert!(!applied_after_final);
    assert_eq!(fixture.unsubscribes(0), vec![PoolShape::Swaps]);
}

#[rstest]
fn test_duplicate_unsubscribe_preserves_peer_demand() {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];
    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture.subscribe(1, PoolShape::Swaps, client_id);

    fixture.unsubscribe(0, PoolShape::Swaps, client_id);
    fixture.unsubscribe(0, PoolShape::Swaps, client_id);

    assert!(fixture.updater_applies_swap());
    assert!(fixture.unsubscribes(0).is_empty());
}

#[rstest]
fn test_subscription_without_client_sets_up_no_updater() {
    let mut fixture = DefiFixture::new(true);

    fixture.subscribe(0, PoolShape::Swaps, ClientId::from("DEFI-MISSING"));

    assert!(!fixture.has_profiler());
    assert!(fixture.subscribes(0).is_empty());
    assert!(fixture.subscribes(1).is_empty());
}

#[rstest]
fn test_failed_final_client_unsubscribe_releases_updater() {
    let mut fixture = DefiFixture::new(true);
    let client_id = ClientId::from("DEFI-FAILING-UNSUBSCRIBE");
    let (client, controls) = RecordingDefiClient::new(client_id);
    controls.fail_unsubscribe.set(true);
    let adapter = DataClientAdapter::new(client_id, None, false, false, Box::new(client));
    fixture.engine.borrow_mut().register_client(adapter, None);

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    let applied_before = fixture.updater_applies_swap();

    fixture.unsubscribe(0, PoolShape::Swaps, client_id);

    assert!(applied_before);
    assert!(!fixture.updater_applies_swap());
}

#[rstest]
fn test_complete_pool_overlaps_narrow_shape(
    #[values(
        PoolShape::Swaps,
        PoolShape::LiquidityUpdates,
        PoolShape::FeeCollects,
        PoolShape::FlashEvents
    )]
    narrow: PoolShape,
    #[values(true, false)] pool_first: bool,
) {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];
    fixture.subscribe(0, PoolShape::Pool, client_id);
    fixture.subscribe(1, narrow, client_id);

    let (first, second) = if pool_first {
        ((0, PoolShape::Pool), (1, narrow))
    } else {
        ((1, narrow), (0, PoolShape::Pool))
    };

    fixture.unsubscribe(first.0, first.1, client_id);
    let applied_after_first = fixture.updater_applies_swap();
    let unsubscribes_after_first = fixture.unsubscribes(0);

    fixture.unsubscribe(second.0, second.1, client_id);
    let applied_after_final = fixture.updater_applies_swap();

    assert!(applied_after_first);
    assert_eq!(unsubscribes_after_first, vec![first.1]);
    assert!(!applied_after_final);
    assert_eq!(fixture.unsubscribes(0), vec![first.1, second.1]);
}

#[rstest]
fn test_pool_demand_is_independent_per_client() {
    let mut fixture = DefiFixture::new(true);
    let (client_a, client_b) = (fixture.client_ids[0], fixture.client_ids[1]);
    fixture.subscribe(0, PoolShape::Swaps, client_a);
    fixture.subscribe(1, PoolShape::Swaps, client_b);

    fixture.unsubscribe(0, PoolShape::Swaps, client_a);
    let applied_after_first = fixture.updater_applies_swap();
    let client_b_after_first = fixture.unsubscribes(1);

    fixture.unsubscribe(1, PoolShape::Swaps, client_b);
    let applied_after_final = fixture.updater_applies_swap();

    assert_eq!(fixture.subscribes(0), vec![PoolShape::Swaps]);
    assert_eq!(fixture.subscribes(1), vec![PoolShape::Swaps]);
    assert_eq!(fixture.unsubscribes(0), vec![PoolShape::Swaps]);
    assert!(applied_after_first);
    assert!(client_b_after_first.is_empty());
    assert!(!applied_after_final);
    assert_eq!(fixture.unsubscribes(1), vec![PoolShape::Swaps]);
}

#[rstest]
fn test_subscribed_accessors_aggregate_across_clients_and_blocks_unsubscribe_preserves_updater() {
    let mut fixture = DefiFixture::new(true);
    let (client_a, client_b) = (fixture.client_ids[0], fixture.client_ids[1]);
    let pool_id = fixture.instrument_id();
    let swaps_id = InstrumentId::from("WBTC/USDC.UNISWAPV3");
    let liquidity_id = InstrumentId::from("DAI/USDC.UNISWAPV3");
    let collects_id = InstrumentId::from("LINK/ETH.UNISWAPV3");
    let flash_id = InstrumentId::from("UNI/ETH.UNISWAPV3");

    {
        let mut engine = fixture.engine.borrow_mut();
        engine
            .execute_defi_subscribe(DefiSubscribeCommand::Blocks(SubscribeBlocks {
                chain: Blockchain::Ethereum,
                client_id: Some(client_a),
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                params: None,
            }))
            .unwrap();

        engine
            .execute_defi_subscribe(DefiSubscribeCommand::Blocks(SubscribeBlocks {
                chain: Blockchain::Arbitrum,
                client_id: Some(client_b),
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                params: None,
            }))
            .unwrap();

        engine
            .execute_defi_subscribe(DefiSubscribeCommand::Pool(SubscribePool {
                instrument_id: pool_id,
                client_id: Some(client_a),
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                params: None,
            }))
            .unwrap();

        engine
            .execute_defi_subscribe(DefiSubscribeCommand::PoolSwaps(SubscribePoolSwaps {
                instrument_id: swaps_id,
                client_id: Some(client_b),
                command_id: UUID4::new(),
                ts_init: UnixNanos::default(),
                params: None,
            }))
            .unwrap();

        engine
            .execute_defi_subscribe(DefiSubscribeCommand::PoolLiquidityUpdates(
                SubscribePoolLiquidityUpdates {
                    instrument_id: liquidity_id,
                    client_id: Some(client_a),
                    command_id: UUID4::new(),
                    ts_init: UnixNanos::default(),
                    params: None,
                },
            ))
            .unwrap();

        engine
            .execute_defi_subscribe(DefiSubscribeCommand::PoolFeeCollects(
                SubscribePoolFeeCollects {
                    instrument_id: collects_id,
                    client_id: Some(client_b),
                    command_id: UUID4::new(),
                    ts_init: UnixNanos::default(),
                    params: None,
                },
            ))
            .unwrap();

        engine
            .execute_defi_subscribe(DefiSubscribeCommand::PoolFlashEvents(
                SubscribePoolFlashEvents {
                    instrument_id: flash_id,
                    client_id: Some(client_a),
                    command_id: UUID4::new(),
                    ts_init: UnixNanos::default(),
                    params: None,
                },
            ))
            .unwrap();
    }

    let (blocks, pools, swaps, liquidity, collects, flash) = {
        let engine = fixture.engine.borrow();

        (
            engine.subscribed_blocks(),
            engine.subscribed_pools(),
            engine.subscribed_pool_swaps(),
            engine.subscribed_pool_liquidity_updates(),
            engine.subscribed_pool_fee_collects(),
            engine.subscribed_pool_flash(),
        )
    };

    assert_eq!(blocks.len(), 2);
    assert!(blocks.contains(&Blockchain::Ethereum));
    assert!(blocks.contains(&Blockchain::Arbitrum));
    assert_eq!(pools, vec![pool_id]);
    assert_eq!(swaps, vec![swaps_id]);
    assert_eq!(liquidity, vec![liquidity_id]);
    assert_eq!(collects, vec![collects_id]);
    assert_eq!(flash, vec![flash_id]);

    // Unsubscribing blocks must not release the active pool updater
    fixture
        .engine
        .borrow_mut()
        .execute_defi_unsubscribe(&DefiUnsubscribeCommand::Blocks(UnsubscribeBlocks {
            chain: Blockchain::Ethereum,
            client_id: Some(client_a),
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
        }))
        .unwrap();

    assert_eq!(
        fixture.engine.borrow().subscribed_blocks(),
        vec![Blockchain::Arbitrum]
    );
    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_external_client_skips_defi_subscribe_unsubscribe_and_request() {
    let external_client = ClientId::from("DEFI-EXTERNAL");

    let config = DataEngineConfig {
        external_clients: Some(vec![external_client]),
        debug: true,
        ..Default::default()
    };

    let fixture = DefiFixture::with_config(true, Some(config));
    let instrument_id = fixture.instrument_id();

    // Register a recording client with an active subscription so removing any external-client
    // guard produces an observable command or subscription state change
    let (client, controls) = RecordingDefiClient::new(external_client);
    let mut adapter = DataClientAdapter::new(external_client, None, false, false, Box::new(client));
    adapter.execute_defi_subscribe(DefiSubscribeCommand::PoolSwaps(SubscribePoolSwaps {
        instrument_id,
        client_id: Some(external_client),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
    }));

    controls.commands.borrow_mut().clear();
    fixture.engine.borrow_mut().register_client(adapter, None);

    // Subscribe a distinct pool shape on the cached pool so bypassing the guard would also
    // invoke `setup_pool_updater` and create a profiler for `instrument_id`
    let sub = DefiSubscribeCommand::PoolLiquidityUpdates(SubscribePoolLiquidityUpdates {
        instrument_id,
        client_id: Some(external_client),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
    });

    let unsub = DefiUnsubscribeCommand::PoolSwaps(UnsubscribePoolSwaps {
        instrument_id,
        client_id: Some(external_client),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
    });

    let req = DefiRequestCommand::PoolSnapshot(RequestPoolSnapshot::new(
        instrument_id,
        Some(external_client),
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));

    let mut engine = fixture.engine.borrow_mut();
    engine.execute_defi_subscribe(sub).unwrap();
    engine.execute_defi_unsubscribe(&unsub).unwrap();
    engine.execute_defi_request(req).unwrap();
    let subscribed_swaps = engine.subscribed_pool_swaps();
    let subscribed_liquidity = engine.subscribed_pool_liquidity_updates();
    drop(engine);

    assert!(controls.commands.borrow().is_empty());
    assert_eq!(subscribed_swaps, vec![instrument_id]);
    assert!(subscribed_liquidity.is_empty());
    assert!(!fixture.has_profiler());
}

#[rstest]
fn test_unsubscribe_unknown_client_preserves_active_pool_updater() {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];
    fixture.subscribe(0, PoolShape::Swaps, client_id);

    let unsub = DefiUnsubscribeCommand::PoolSwaps(UnsubscribePoolSwaps {
        instrument_id: fixture.instrument_id(),
        client_id: Some(ClientId::from("DEFI-MISSING")),
        command_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
    });

    fixture
        .engine
        .borrow_mut()
        .execute_defi_unsubscribe(&unsub)
        .unwrap();

    assert!(fixture.updater_applies_swap());
    assert!(fixture.unsubscribes(0).is_empty());
}
