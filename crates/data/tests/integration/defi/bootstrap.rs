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

use std::sync::Arc;

use alloy_primitives::U256;
use nautilus_common::messages::{
    data::DataCommand,
    defi::{DefiRequestCommand, DefiSubscribeCommand, SubscribePoolSwaps},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::client::DataClientAdapter;
use nautilus_model::{
    defi::{DefiData, PoolProfiler},
    identifiers::ClientId,
};
use rstest::rstest;

use super::{DefiFixture, PoolShape};
use crate::common::defi::{
    RecordingDefiClient, create_test_fee_protocol_collect, create_test_fee_protocol_update,
};

#[rstest]
fn test_canceled_bootstrap_response_cannot_activate_later_subscription() {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let snapshot = fixture.snapshot();
    let snapshot_block = snapshot.block_position.number;
    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture.publish_swap_at(snapshot_block + 1);
    fixture.unsubscribe(0, PoolShape::Swaps, client_id);
    fixture.subscribe(1, PoolShape::Swaps, client_id);
    fixture.publish_swap_at(snapshot_block);
    fixture.publish_swap_at(snapshot_block + 2);
    let requests = fixture.snapshot_requests(0);
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));

    fixture.respond(requests[0], snapshot.clone());
    let installed_by_stale = fixture.has_profiler();
    fixture.respond(requests[1], snapshot.clone());

    assert_eq!(requests.len(), 2);
    assert_ne!(requests[0], requests[1]);
    assert!(!installed_by_stale);
    assert_eq!(fixture.profiler_last_block(), Some(snapshot_block + 2));
    // Only the current bootstrap's post-snapshot swap applies; the canceled buffer is gone
    assert_eq!(
        fixture.profiler_total_swaps(),
        Some(snapshot.analytics.total_swaps + 1)
    );
    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_replayed_pool_snapshot_hydrates_pending_bootstrap_and_applies_buffered_events_in_order() {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let mut snapshot = fixture.snapshot();
    snapshot.block_position.transaction_index = 2;
    snapshot.block_position.log_index = 5;
    snapshot.state.protocol_fees_token0 = U256::from(100_u64);
    snapshot.state.protocol_fees_token1 = U256::from(200_u64);
    let snap_block = snapshot.block_position.number;

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));

    // Deliver buffered events out of order around the snapshot position (snap_block, 2, 5)
    fixture.publish_swap_at_position(snap_block + 1, 0, 1); // After snapshot (block)
    fixture.publish_swap_at_position(snap_block, 2, 5); // Exact snapshot pos: skipped
    fixture.publish_swap_at_position(snap_block, 1, 9); // Earlier tx: skipped
    fixture.publish_swap_at_position(snap_block, 3, 0); // Same block, later tx: applied
    fixture.publish_swap_at_position(snap_block, 2, 6); // Same block & tx, later log: applied

    let fee_update = create_test_fee_protocol_update(
        fixture.instrument_id(),
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        snap_block + 1,
        1,
        0,
        4,
        6,
    );
    let fee_collect = create_test_fee_protocol_collect(
        fixture.instrument_id(),
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        snap_block + 1,
        2,
        0,
        30,
        50,
    );

    {
        let mut engine = fixture.engine.borrow_mut();
        engine.process_defi_data(DefiData::PoolFeeProtocolCollect(fee_collect));
        engine.process_defi_data(DefiData::PoolFeeProtocolUpdate(fee_update));
        engine.process_defi_data(DefiData::PoolSnapshot(snapshot.clone()));
    }

    assert!(fixture.has_profiler());
    // 3 post-snapshot swaps applied on top of snapshot's swap count
    assert_eq!(
        fixture.profiler_total_swaps(),
        Some(snapshot.analytics.total_swaps + 3)
    );
    assert_eq!(
        fixture.profiler_last_position(),
        Some((snap_block + 1, 2, 0))
    );
    assert_eq!(fixture.profiler_fee_protocol(), Some((6 << 4) | 4));
    assert_eq!(
        fixture.profiler_protocol_fees(),
        Some((U256::from(70_u64), U256::from(150_u64)))
    );
    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_unexpected_replayed_pool_snapshot_is_ignored() {
    let fixture = DefiFixture::new(true);
    let snapshot = fixture.snapshot();

    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::PoolSnapshot(snapshot));

    assert!(!fixture.has_profiler());
}

#[rstest]
fn test_stale_snapshot_response_preserves_pending_bootstrap_and_buffer() {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let snapshot = fixture.snapshot();
    let snap_block = snapshot.block_position.number;

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));
    fixture.publish_swap_at(snap_block + 1);
    let real_request_id = fixture.snapshot_requests(0)[0];

    // Stale correlation ID must not install profiler or clear the buffered swap
    fixture.respond(UUID4::new(), snapshot.clone());
    assert!(!fixture.has_profiler());

    fixture.respond(real_request_id, snapshot.clone());
    assert!(fixture.has_profiler());
    assert_eq!(
        fixture.profiler_total_swaps(),
        Some(snapshot.analytics.total_swaps + 1)
    );
    assert_eq!(fixture.profiler_last_block(), Some(snap_block + 1));
    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_snapshot_request_failure_does_not_leave_pending_state() {
    let fixture = DefiFixture::new(false);
    let client_id = ClientId::from("DEFI-FLAKY-REQUEST");
    let (client, controls) = RecordingDefiClient::new(client_id);
    controls.fail_request.set(true);
    let adapter = DataClientAdapter::new(client_id, None, false, false, Box::new(client));
    fixture.engine.borrow_mut().register_client(adapter, None);

    let instrument_id = fixture.instrument_id();

    let make_sub = || {
        DefiSubscribeCommand::PoolSwaps(SubscribePoolSwaps {
            instrument_id,
            client_id: Some(client_id),
            command_id: UUID4::new(),
            ts_init: UnixNanos::default(),
            params: None,
        })
    };

    // First subscribe fails snapshot request and must not leave pending bootstrap stuck
    fixture
        .engine
        .borrow_mut()
        .execute_defi_subscribe(make_sub())
        .unwrap();

    let requests_after_failure = controls
        .commands
        .borrow()
        .iter()
        .filter(|c| {
            matches!(
                c,
                DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(_))
            )
        })
        .count();

    assert_eq!(controls.request_attempts.get(), 1);
    assert_eq!(requests_after_failure, 0);

    controls.fail_request.set(false);
    fixture
        .engine
        .borrow_mut()
        .execute_defi_subscribe(make_sub())
        .unwrap();

    let requests_after_retry = controls
        .commands
        .borrow()
        .iter()
        .filter(|c| {
            matches!(
                c,
                DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(_))
            )
        })
        .count();

    assert_eq!(controls.request_attempts.get(), 2);
    assert_eq!(requests_after_retry, 1);
}

#[rstest]
fn test_setup_pool_updater_for_uninitialized_cached_pool_creates_profiler() {
    let mut fixture = DefiFixture::new(false);
    let mut pool = fixture.pool.clone();
    pool.initial_sqrt_price_x96 = None;
    pool.initial_tick = None;
    fixture
        .engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_pool(pool)
        .unwrap();

    fixture.subscribe(0, PoolShape::Swaps, fixture.client_ids[0]);

    assert!(fixture.has_profiler());
    assert!(fixture.snapshot_requests(0).is_empty());

    let instrument_id = fixture.instrument_id();
    let initial_price = fixture.pool.initial_sqrt_price_x96.unwrap();

    {
        let engine = fixture.engine.borrow();
        let mut cache = engine.cache().borrow_mut();
        let profiler = cache.pool_profiler_mut(&instrument_id).unwrap();
        assert!(!profiler.is_initialized);
        profiler.initialize(initial_price).unwrap();
    }

    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_setup_pool_updater_reuses_existing_cached_profiler() {
    let mut fixture = DefiFixture::new(true);
    let mut profiler = PoolProfiler::new(Arc::new(fixture.pool.clone()));
    profiler
        .initialize(fixture.pool.initial_sqrt_price_x96.unwrap())
        .unwrap();
    profiler.process_swap(&fixture.swap).unwrap();
    let swaps_before = profiler.analytics.total_swaps;
    fixture
        .engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_pool_profiler(profiler)
        .unwrap();

    fixture.subscribe(0, PoolShape::Swaps, fixture.client_ids[0]);

    assert!(fixture.snapshot_requests(0).is_empty());
    assert_eq!(fixture.profiler_total_swaps(), Some(swaps_before));
    assert!(fixture.updater_applies_swap());
    assert_eq!(fixture.profiler_total_swaps(), Some(swaps_before + 1));
}

#[rstest]
fn test_hydrate_pool_profiler_replaces_existing_cached_profiler() {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let snapshot = fixture.snapshot();
    let snap_block = snapshot.block_position.number;

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));

    let mut existing = PoolProfiler::new(Arc::new(fixture.pool.clone()));
    existing
        .initialize(fixture.pool.initial_sqrt_price_x96.unwrap())
        .unwrap();
    fixture
        .engine
        .borrow()
        .cache()
        .borrow_mut()
        .add_pool_profiler(existing)
        .unwrap();
    assert_eq!(fixture.profiler_total_swaps(), Some(0));

    let request_id = fixture.snapshot_requests(0)[0];
    fixture.respond(request_id, snapshot.clone());

    assert_eq!(
        fixture.profiler_total_swaps(),
        Some(snapshot.analytics.total_swaps)
    );
    assert_eq!(fixture.profiler_last_block(), Some(snap_block));
    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_hydrate_pool_profiler_missing_pool_abandons_pending_and_buffer() {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let snapshot = fixture.snapshot();
    let snap_block = snapshot.block_position.number;

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture.publish_swap_at(snap_block + 1);
    let first_request_id = fixture.snapshot_requests(0)[0];

    // Snapshot arrives before the pool is cached, abandoning both pending state and buffer
    fixture.respond(first_request_id, snapshot.clone());
    assert!(!fixture.has_profiler());

    // A later subscribe issues a fresh snapshot request, and hydration sees no stale buffered swap
    fixture.subscribe(1, PoolShape::Swaps, client_id);
    let requests = fixture.snapshot_requests(0);
    assert_eq!(requests.len(), 2);
    assert_ne!(requests[0], requests[1]);

    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));
    fixture.respond(requests[1], snapshot.clone());

    assert!(fixture.has_profiler());
    assert_eq!(
        fixture.profiler_total_swaps(),
        Some(snapshot.analytics.total_swaps)
    );
    assert_eq!(fixture.profiler_last_block(), Some(snap_block));
    assert!(fixture.updater_applies_swap());
}
