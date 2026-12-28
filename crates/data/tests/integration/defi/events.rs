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

use std::sync::Arc;

use alloy_primitives::U256;
use nautilus_common::{
    defi::switchboard,
    messages::defi::{DefiRequestCommand, RequestPoolSnapshot},
    msgbus::{self, stubs::get_typed_message_saving_handler},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_data::client::DataClientAdapter;
use nautilus_model::{
    defi::{
        Block, Blockchain, DefiData, Pool, PoolFeeCollect, PoolFlash, PoolLiquidityUpdate, PoolSwap,
    },
    identifiers::ClientId,
};
use rstest::rstest;

use super::{DefiFixture, PoolShape};
use crate::common::defi::{
    RecordingDefiClient, create_test_block, create_test_fee_collect,
    create_test_fee_protocol_collect, create_test_fee_protocol_update, create_test_flash,
    create_test_liquidity_update, create_test_swap, test_chain, test_dex, test_instrument_id,
};

#[rstest]
fn test_process_defi_data_publishes_block_and_pool_events() {
    let fixture = DefiFixture::new(false);
    let instrument_id = test_instrument_id();
    let chain = test_chain();
    let dex = test_dex(&chain);

    let (block_handler, block_saver) = get_typed_message_saving_handler::<Block>(None);
    let block_topic = switchboard::get_defi_blocks_topic(Blockchain::Ethereum);
    msgbus::subscribe_defi_blocks(block_topic.into(), block_handler, None);

    let (swap_handler, swap_saver) = get_typed_message_saving_handler::<PoolSwap>(None);
    let swap_topic = switchboard::get_defi_pool_swaps_topic(instrument_id);
    msgbus::subscribe_defi_swaps(swap_topic.into(), swap_handler, None);

    let (liq_handler, liq_saver) = get_typed_message_saving_handler::<PoolLiquidityUpdate>(None);
    let liq_topic = switchboard::get_defi_liquidity_topic(instrument_id);
    msgbus::subscribe_defi_liquidity(liq_topic.into(), liq_handler, None);

    let (collect_handler, collect_saver) = get_typed_message_saving_handler::<PoolFeeCollect>(None);
    let collect_topic = switchboard::get_defi_collect_topic(instrument_id);
    msgbus::subscribe_defi_collects(collect_topic.into(), collect_handler, None);

    let (flash_handler, flash_saver) = get_typed_message_saving_handler::<PoolFlash>(None);
    let flash_topic = switchboard::get_defi_flash_topic(instrument_id);
    msgbus::subscribe_defi_flash(flash_topic.into(), flash_handler, None);

    let block = create_test_block(Blockchain::Ethereum, 500);
    let swap = create_test_swap(
        instrument_id,
        Arc::clone(&chain),
        Arc::clone(&dex),
        501,
        0,
        0,
    );
    let liquidity = create_test_liquidity_update(
        instrument_id,
        Arc::clone(&chain),
        Arc::clone(&dex),
        502,
        0,
        0,
    );
    let collect = create_test_fee_collect(
        instrument_id,
        Arc::clone(&chain),
        Arc::clone(&dex),
        503,
        0,
        0,
    );
    let flash = create_test_flash(instrument_id, chain, dex, 504, 0, 0);

    {
        let mut engine = fixture.engine.borrow_mut();
        engine.process_defi_data(DefiData::Block(block.clone()));
        engine.process_defi_data(DefiData::PoolSwap(swap.clone()));
        engine.process_defi_data(DefiData::PoolLiquidityUpdate(liquidity.clone()));
        engine.process_defi_data(DefiData::PoolFeeCollect(collect.clone()));
        engine.process_defi_data(DefiData::PoolFlash(flash.clone()));
    }

    assert_eq!(fixture.engine.borrow().data_count(), 5);
    assert_eq!(block_saver.get_messages(), vec![block]);
    assert_eq!(swap_saver.get_messages(), vec![swap]);
    assert_eq!(liq_saver.get_messages(), vec![liquidity]);
    assert_eq!(collect_saver.get_messages(), vec![collect]);
    assert_eq!(flash_saver.get_messages(), vec![flash]);
}

#[rstest]
fn test_process_fee_protocol_update_applies_in_place_and_rejects_invalid_packing() {
    let mut fixture = DefiFixture::new(true);
    let instrument_id = fixture.instrument_id();

    // Without a cached profiler, protocol fee updates are ignored without error
    let ignored_update = create_test_fee_protocol_update(
        instrument_id,
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        900,
        0,
        0,
        4,
        4,
    );
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::PoolFeeProtocolUpdate(ignored_update));
    assert!(!fixture.has_profiler());

    fixture.subscribe(0, PoolShape::Swaps, fixture.client_ids[0]);
    assert_eq!(fixture.profiler_fee_protocol(), Some(0));

    let valid_update = create_test_fee_protocol_update(
        instrument_id,
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        1001,
        1,
        2,
        5,
        7,
    );
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::PoolFeeProtocolUpdate(valid_update));
    assert_eq!(fixture.profiler_fee_protocol(), Some((7 << 4) | 5));
    assert_eq!(fixture.profiler_last_position(), Some((1001, 1, 2)));

    // Out-of-range Uniswap V3 nibble fails packing and leaves fee_protocol unchanged
    let invalid_update = create_test_fee_protocol_update(
        instrument_id,
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        1002,
        0,
        0,
        16,
        0,
    );
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::PoolFeeProtocolUpdate(invalid_update));
    assert_eq!(fixture.profiler_fee_protocol(), Some((7 << 4) | 5));
    assert_eq!(fixture.profiler_last_position(), Some((1001, 1, 2)));
}

#[rstest]
fn test_process_fee_protocol_collect_applies_in_place_to_cached_profiler() {
    let mut fixture = DefiFixture::new(true);
    let instrument_id = fixture.instrument_id();

    let ignored_collect = create_test_fee_protocol_collect(
        instrument_id,
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        900,
        0,
        0,
        10,
        20,
    );
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::PoolFeeProtocolCollect(ignored_collect));
    assert!(!fixture.has_profiler());

    fixture.subscribe(0, PoolShape::Swaps, fixture.client_ids[0]);

    {
        let engine = fixture.engine.borrow();
        let mut cache = engine.cache().borrow_mut();
        let profiler = cache.pool_profiler_mut(&instrument_id).unwrap();
        profiler.state.protocol_fees_token0 = U256::from(500_u64);
        profiler.state.protocol_fees_token1 = U256::from(300_u64);
    }

    let collect = create_test_fee_protocol_collect(
        instrument_id,
        Arc::clone(&fixture.pool.chain),
        Arc::clone(&fixture.pool.dex),
        1005,
        2,
        1,
        125,
        400, // Exceeds accrued 300; saturates to 0
    );
    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::PoolFeeProtocolCollect(collect));

    assert_eq!(
        fixture.profiler_protocol_fees(),
        Some((U256::from(375_u64), U256::ZERO))
    );
    assert_eq!(fixture.profiler_last_position(), Some((1005, 2, 1)));
}

#[rstest]
fn test_process_invalid_pool_does_not_cache_or_publish() {
    let fixture = DefiFixture::new(false);
    let mut invalid_pool = fixture.pool.clone();
    invalid_pool.token0.symbol.clear();

    let (pool_handler, pool_saver) = get_typed_message_saving_handler::<Pool>(None);
    let pool_topic = switchboard::get_defi_pool_topic(invalid_pool.instrument_id);
    msgbus::subscribe_defi_pools(pool_topic.into(), pool_handler, None);

    fixture
        .engine
        .borrow_mut()
        .process_defi_data(DefiData::Pool(invalid_pool.clone()));

    let engine = fixture.engine.borrow();
    let cache = engine.cache().borrow();
    assert!(cache.pool(&invalid_pool.instrument_id).is_none());
    assert!(cache.instrument(&invalid_pool.instrument_id).is_none());
    assert!(pool_saver.get_messages().is_empty());
}

#[rstest]
fn test_execute_defi_request_errors_for_missing_client_and_client_failure() {
    let fixture = DefiFixture::new(false);
    let instrument_id = fixture.instrument_id();

    let missing_req = DefiRequestCommand::PoolSnapshot(RequestPoolSnapshot::new(
        instrument_id,
        Some(ClientId::from("DEFI-MISSING")),
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));
    let missing_err = fixture
        .engine
        .borrow_mut()
        .execute_defi_request(missing_req)
        .unwrap_err();
    assert!(missing_err.to_string().contains("no client found"));

    let failing_client_id = ClientId::from("DEFI-FAIL-REQ");
    let (client, controls) = RecordingDefiClient::new(failing_client_id);
    controls.fail_request.set(true);
    let adapter = DataClientAdapter::new(failing_client_id, None, false, false, Box::new(client));
    fixture.engine.borrow_mut().register_client(adapter, None);

    let failing_req = DefiRequestCommand::PoolSnapshot(RequestPoolSnapshot::new(
        instrument_id,
        Some(failing_client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));
    let client_err = fixture
        .engine
        .borrow_mut()
        .execute_defi_request(failing_req)
        .unwrap_err();
    assert!(
        client_err
            .to_string()
            .contains("Data client DEFI-FAIL-REQ request failed")
    );
}
