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

use nautilus_data::client::DataClientAdapter;
use nautilus_model::{defi::DefiData, identifiers::ClientId};
use rstest::rstest;

use super::{DefiFixture, PoolShape};
use crate::common::defi::RecordingDefiClient;

#[rstest]
fn test_reset_discards_pending_bootstrap() {
    let mut fixture = DefiFixture::new(false);
    fixture.subscribe(0, PoolShape::Swaps, fixture.client_ids[0]);

    fixture.engine.borrow_mut().reset();
    let installed_by_stale = fixture.answer_first_request_then_resubscribe();

    assert!(!installed_by_stale);
    assert!(fixture.has_profiler());
    assert!(fixture.updater_applies_swap());
}

#[rstest]
#[tokio::test]
async fn test_disconnect_discards_pending_bootstrap() {
    let mut fixture = DefiFixture::new(false);
    fixture.subscribe(0, PoolShape::Swaps, fixture.client_ids[0]);

    fixture.disconnect().await;
    let installed_by_stale = fixture.answer_first_request_then_resubscribe();

    assert!(!installed_by_stale);
    assert!(fixture.has_profiler());
    assert!(fixture.updater_applies_swap());
}

#[rstest]
fn test_reset_releases_active_pool_updater() {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];
    fixture.subscribe(0, PoolShape::Swaps, client_id);
    let applied_before = fixture.updater_applies_swap();

    fixture.engine.borrow_mut().reset();

    assert!(applied_before);
    assert!(!fixture.updater_applies_swap());
}

#[rstest]
#[tokio::test]
async fn test_disconnect_preserves_active_pool_updater() {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];
    fixture.subscribe(0, PoolShape::Swaps, client_id);
    let applied_before = fixture.updater_applies_swap();

    fixture.disconnect().await;

    assert!(applied_before);
    assert!(fixture.updater_applies_swap());
}

#[rstest]
#[tokio::test]
async fn test_reset_and_disconnect_clear_buffered_bootstrap_events(
    #[values(false, true)] use_disconnect: bool,
) {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let snapshot = fixture.snapshot();
    let snap_block = snapshot.block_position.number;

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture.publish_swap_at(snap_block + 1);

    if use_disconnect {
        fixture.disconnect().await;
    } else {
        fixture.engine.borrow_mut().reset();
    }

    fixture.subscribe(1, PoolShape::Swaps, client_id);
    let requests = fixture.snapshot_requests(0);
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));
    fixture.respond(*requests.last().unwrap(), snapshot.clone());

    assert!(fixture.has_profiler());
    assert_eq!(
        fixture.profiler_total_swaps(),
        Some(snapshot.analytics.total_swaps)
    );
    assert_eq!(fixture.profiler_last_block(), Some(snap_block));
}

#[rstest]
#[tokio::test]
async fn test_disconnect_failure_still_discards_pending_bootstrap_and_buffer() {
    let mut fixture = DefiFixture::new(false);
    let client_id = fixture.client_ids[0];
    let failing_client_id = ClientId::from("DEFI-FAIL-DISCONNECT");
    let (client, controls) = RecordingDefiClient::new(failing_client_id);
    controls.fail_disconnect.set(true);

    let adapter = DataClientAdapter::new(failing_client_id, None, false, false, Box::new(client));
    fixture.engine.borrow_mut().register_client(adapter, None);

    let snapshot = fixture.snapshot();
    let snap_block = snapshot.block_position.number;

    fixture.subscribe(0, PoolShape::Swaps, client_id);
    fixture.publish_swap_at(snap_block + 1);
    let stale_request_id = fixture.snapshot_requests(0)[0];

    let err = fixture.try_disconnect().await.unwrap_err();
    assert!(
        err.to_string()
            .contains("Failed to disconnect data clients: DEFI-FAIL-DISCONNECT")
    );

    // A stale response from before the failed disconnect must not install a profiler
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(fixture.pool.clone()));
    fixture.respond(stale_request_id, snapshot.clone());
    assert!(!fixture.has_profiler());

    // Starting a new bootstrap after clearing cached pool must not replay the stale buffered swap
    fixture.engine.borrow().cache().borrow_mut().reset();
    fixture.subscribe(1, PoolShape::Swaps, client_id);
    let requests = fixture.snapshot_requests(0);
    assert_eq!(requests.len(), 2);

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
}

#[rstest]
fn test_stop_blocks_new_defi_subscribe_until_start() {
    let mut fixture = DefiFixture::new(true);
    let client_id = fixture.client_ids[0];

    fixture.engine.borrow_mut().stop();
    fixture.subscribe(0, PoolShape::Swaps, client_id);
    assert!(fixture.subscribes(0).is_empty());

    fixture.engine.borrow_mut().start();
    fixture.subscribe(1, PoolShape::LiquidityUpdates, client_id);
    assert_eq!(fixture.subscribes(0), vec![PoolShape::LiquidityUpdates]);
}
