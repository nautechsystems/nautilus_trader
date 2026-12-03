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

//! Kernel-level integration tests for the event-store run lifecycle (Phase 7).
//!
//! Exercises the SPEC contract end-to-end through [`NautilusKernel`]: kernel boot
//! recovers crashed predecessors and a kernel that drops without explicit teardown
//! still seals the run via [`Drop`].

use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

use ahash::AHashMap;
use bytes::Bytes;
use indexmap::IndexMap;
use nautilus_common::{
    cache::{
        Cache,
        database::{CacheDatabaseAdapter, CacheMap},
    },
    clock::{Clock, VirtualClock},
    signal::Signal,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_event_store::{
    AppendEntry, CacheReplayError, EventStore, EventStoreConfig, EventStoreEntry,
    EventStoreLifecycle, EventStoreReader, Headers, MemoryBackend, PAYLOAD_TYPE_ACCOUNT_STATE,
    PAYLOAD_TYPE_ORDER_FILLED, RedbBackend, RegisteredComponents, RetentionMode, RunIdentity,
    RunManifest, RunStatus, SnapshotAnchor, Topic, apply_cache_replay_entry,
    capture::builtins::encode_position_event, compute_entry_hash, compute_snapshot_content_hash,
    encode_account_state, encode_order_filled, recover_predecessors, replay_cache_snapshot_tail,
};
use nautilus_execution::engine::{
    ExecutionEngine, config::ExecutionEngineConfig, stubs::StubExecutionClient,
};
use nautilus_model::{
    accounts::{AccountAny, CashAccount},
    data::{
        Bar, CustomData, DataType, FundingRateUpdate, InstrumentClose, QuoteTick, TradeTick,
        greeks::{GreeksData, YieldCurve},
    },
    enums::{OmsType, OrderSide, OrderStatus, OrderType},
    events::{
        AccountState, OrderEventAny, OrderFilled, OrderSnapshot, PositionChanged, PositionEvent,
        PositionOpened, account::stubs::cash_account_state_million_usd,
        order::spec::OrderFilledSpec, position::snapshot::PositionSnapshot,
    },
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId,
        TraderId, Venue, VenueOrderId,
    },
    instruments::{
        CurrencyPair, Instrument, InstrumentAny, SyntheticInstrument, stubs::audusd_sim,
    },
    orderbook::OrderBook,
    orders::{Order, OrderAny, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
    position::Position,
    stubs::TestDefault,
    types::{Currency, Money, Quantity},
};
use nautilus_system::{KernelEventStore, NautilusKernelBuilder};
use parking_lot::{Mutex, MutexGuard};
use rstest::rstest;
use tempfile::TempDir;
use ustr::Ustr;

static KERNEL_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_kernel_test() -> MutexGuard<'static, ()> {
    KERNEL_TEST_LOCK.lock()
}

fn event_store_factory(
    config: EventStoreConfig,
) -> impl FnOnce(UUID4, Rc<RefCell<dyn Clock>>) -> anyhow::Result<Box<dyn KernelEventStore>> + 'static
{
    move |instance_id, clock| {
        Ok(Box::new(EventStoreLifecycle::boot(
            Some(config),
            instance_id,
            clock,
        )?))
    }
}

fn config_with(base_dir: PathBuf) -> EventStoreConfig {
    EventStoreConfig {
        base_dir,
        identity: RunIdentity {
            binary_hash: "deadbeef".to_string(),
            schema_version: 1,
            crate_versions: "feedface".to_string(),
            feature_flags: Vec::new(),
            adapter_versions: IndexMap::new(),
            config_hash: "cafebabe".to_string(),
            seed: None,
        },
        retention: RetentionMode::Full,
        replay_from_run_id: None,
        data_markers: None,
        channel_capacity: 64,
        max_batch_entries: 1,
        max_batch_latency: Duration::from_millis(2),
        halt_threshold: Duration::from_secs(2),
        run_started_timeout: Duration::from_secs(2),
    }
}

fn running_manifest(config: &EventStoreConfig, instance_id: UUID4, run_id: &str) -> RunManifest {
    RunManifest {
        run_id: run_id.to_string(),
        parent_run_id: None,
        instance_id: instance_id.to_string(),
        binary_hash: config.identity.binary_hash.clone(),
        schema_version: config.identity.schema_version,
        crate_versions: config.identity.crate_versions.clone(),
        feature_flags: config.identity.feature_flags.clone(),
        adapter_versions: config.identity.adapter_versions.clone(),
        config_hash: config.identity.config_hash.clone(),
        registered_components: RegisteredComponents::default(),
        seed: config.identity.seed,
        start_ts_init: UnixNanos::from(1),
        end_ts_init: None,
        high_watermark: 0,
        status: RunStatus::Running,
    }
}

fn append_account_state(seq: u64, state: &AccountState) -> AppendEntry {
    let encoded = encode_account_state(state).expect("encode account state");
    let topic = Topic::from("events.account.SIM");
    let ts = UnixNanos::from(seq);
    let headers = Headers::empty();
    let hash = compute_entry_hash(
        seq,
        ts,
        ts,
        topic.as_ref(),
        PAYLOAD_TYPE_ACCOUNT_STATE,
        &encoded.payload,
        &headers,
    );
    let entry = EventStoreEntry::new(
        hash,
        seq,
        headers,
        topic,
        Ustr::from(PAYLOAD_TYPE_ACCOUNT_STATE),
        encoded.payload,
        ts,
        ts,
    );

    AppendEntry::without_indices(entry)
}

fn setup_netting_snapshot_engine(
    execution_engine: &mut ExecutionEngine,
    instrument: &CurrencyPair,
) {
    let stub_client = StubExecutionClient::new(
        ClientId::from("STUB"),
        AccountId::test_default(),
        Venue::test_default(),
        OmsType::Netting,
        None,
    );
    execution_engine
        .register_client(Box::new(stub_client))
        .expect("register stub client");
    execution_engine
        .cache()
        .borrow_mut()
        .add_instrument(instrument.clone().into())
        .expect("add instrument");
    execution_engine
        .cache()
        .borrow_mut()
        .add_account(CashAccount::default().into())
        .expect("add account");
}

#[expect(clippy::too_many_arguments)]
fn process_filled_order(
    execution_engine: &mut ExecutionEngine,
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument: &CurrencyPair,
    client_order_id: &str,
    venue_order_id: &str,
    trade_id: &str,
    side: OrderSide,
    quantity: u64,
    position_id: PositionId,
) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument.id)
        .client_order_id(ClientOrderId::from(client_order_id))
        .side(side)
        .quantity(Quantity::from(quantity))
        .build();

    execution_engine
        .cache()
        .borrow_mut()
        .add_order(order.clone(), None, Some(ClientId::from("STUB")), true)
        .expect("add order");
    execution_engine.process(&TestOrderEventStubs::submitted(
        &order,
        AccountId::test_default(),
    ));
    execution_engine.process(&TestOrderEventStubs::accepted(
        &order,
        AccountId::test_default(),
        VenueOrderId::from(venue_order_id),
    ));

    let accepted_order = execution_engine
        .cache()
        .borrow()
        .order_owned(&order.client_order_id())
        .expect("accepted order");
    let instrument_any: InstrumentAny = instrument.clone().into();
    execution_engine.process(&TestOrderEventStubs::filled(
        &accepted_order,
        &instrument_any,
        Some(TradeId::new(trade_id)),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    ));
}

#[rstest]
fn kernel_drop_after_start_seals_run_as_ended() {
    let _guard = lock_kernel_test();

    // Imperative `engine.run()` followed by drop is the dominant backtest pattern;
    // BacktestEngine::end() never calls finalize_stop, and many callers skip
    // dispose(). The kernel's Drop impl is the last-chance seal site, so a normal
    // backtest exit must seal the run as Ended without leaving Running on disk.
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let advanced_ts = UnixNanos::from(1_234_567_890_u64);

    let run_id = {
        let mut kernel = NautilusKernelBuilder::default()
            .with_instance_id(instance_id)
            .with_event_store(event_store_factory(config_with(tmp.path().to_path_buf())))
            .build()
            .expect("kernel");

        kernel.start();

        // Advance the kernel's VirtualClock so the drop-seal ts is distinguishable from 0.
        {
            let mut clock_borrow = kernel.clock.borrow_mut();
            let test_clock = (&mut *clock_borrow as &mut dyn std::any::Any)
                .downcast_mut::<VirtualClock>()
                .expect("kernel clock is a VirtualClock in Backtest environment");
            test_clock.advance_time(advanced_ts, true);
        }

        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .expect("run open after start")
            .to_string()
    };

    let manifests = RedbBackend::list_runs(tmp.path(), &instance_id.to_string()).expect("list");
    let manifest = manifests
        .into_iter()
        .find(|m| m.run_id == run_id)
        .expect("manifest present");
    assert_eq!(
        manifest.status,
        RunStatus::Ended,
        "kernel Drop must seal the run on graceful exit",
    );
    assert_eq!(
        manifest.high_watermark, 2,
        "RunStarted at seq=1 plus RunEnded at seq=2 produces exactly 2 entries",
    );
    assert_eq!(
        manifest.end_ts_init,
        Some(advanced_ts),
        "drop-seal must stamp end_ts_init from the kernel's clock, not a separate object",
    );

    // A second-boot recovery sweep must not chain to a run that closed cleanly.
    let outcome =
        recover_predecessors(tmp.path(), &instance_id.to_string()).expect("recovery sweep");
    assert!(
        outcome.recovered.is_empty(),
        "Ended runs are not predecessors to recover, was {:?}",
        outcome.recovered,
    );
    assert!(outcome.parent_run_id.is_none());
}

#[rstest]
fn kernel_start_installs_snapshot_anchorer_for_execution_snapshots() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let mut config = config_with(tmp.path().to_path_buf());

    // This test drives the async writer through a synchronous anchor round-trip mid-run
    // and then asserts the run sealed. On a loaded CI box the writer thread can be
    // scheduled late, so the default 2s ceilings would misread a slow writer as a
    // fail-stop, skip the seal, and fail the durability assertions. Generous-but-finite
    // ceilings tolerate scheduling jitter while still surfacing a genuinely stuck writer.
    config.halt_threshold = Duration::from_secs(30);
    config.run_started_timeout = Duration::from_secs(30);
    let instrument = audusd_sim();
    let trader_id = TraderId::test_default();
    let strategy_id = StrategyId::test_default();
    let position_id = PositionId::new(format!("{}-{strategy_id}", instrument.id));

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_exec_engine_config(ExecutionEngineConfig {
            snapshot_positions: true,
            ..Default::default()
        })
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");

    {
        let mut exec_engine = kernel.exec_engine.borrow_mut();
        setup_netting_snapshot_engine(&mut exec_engine, &instrument);
    }

    kernel.start();
    let run_id = kernel
        .event_store()
        .expect("event store")
        .run_id()
        .expect("run open after start")
        .to_string();

    {
        let mut exec_engine = kernel.exec_engine.borrow_mut();
        process_filled_order(
            &mut exec_engine,
            trader_id,
            strategy_id,
            &instrument,
            "O-KERNEL-ANCHOR-1",
            "V-KERNEL-ANCHOR-1",
            "T-KERNEL-ANCHOR-1",
            OrderSide::Buy,
            100_000,
            position_id,
        );
        process_filled_order(
            &mut exec_engine,
            trader_id,
            strategy_id,
            &instrument,
            "O-KERNEL-ANCHOR-2",
            "V-KERNEL-ANCHOR-2",
            "T-KERNEL-ANCHOR-2",
            OrderSide::Sell,
            150_000,
            position_id,
        );
    }

    let snapshot = {
        let cache = kernel.cache.borrow();
        let frames = cache
            .position_snapshot_bytes(&position_id)
            .expect("position snapshot");
        assert_eq!(frames.len(), 1);
        frames[0].clone()
    };

    kernel.dispose();

    let reader = RedbBackend::open_sealed(&config.base_dir, &instance_id.to_string(), &run_id)
        .expect("open sealed run");
    let anchor = reader
        .latest_snapshot_anchor()
        .expect("latest snapshot anchor")
        .expect("anchor present");
    let durable_high_watermark = reader.high_watermark().expect("high watermark");

    assert_eq!(
        anchor.blob_ref,
        format!("cache://position-snapshots/{}/0", position_id.as_str()),
    );
    assert_eq!(
        anchor.content_hash,
        compute_snapshot_content_hash(&snapshot),
    );
    assert!(anchor.high_watermark >= 1);
    assert!(
        anchor.high_watermark <= durable_high_watermark,
        "anchor high_watermark {} exceeded durable high_watermark {}",
        anchor.high_watermark,
        durable_high_watermark,
    );
    assert!(
        reader
            .scan_seq(anchor.high_watermark)
            .expect("anchor high-watermark seq")
            .is_some(),
        "anchor must point to an existing durable event",
    );
}

#[rstest]
fn kernel_start_restores_parent_cache_snapshot_and_replays_tail() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let config = config_with(tmp.path().to_path_buf());
    let parent_run_id = "parent-run";
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let position_id = PositionId::new("P-KERNEL-RESTORE-1");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::new("T-KERNEL-RESTORE-1")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    let position = Position::new(&instrument_any, fill.into());
    let mut snapshot_cache = Cache::default();
    let snapshot_ref = snapshot_cache
        .snapshot_position_encoded(&position)
        .expect("snapshot position");
    let anchored_state = cash_account_state_million_usd("100 USD", "0 USD", "100 USD");
    let replayed_state = cash_account_state_million_usd("200 USD", "0 USD", "200 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, parent_run_id))
            .expect("open parent run");
        backend
            .append_batch(&[append_account_state(1, &anchored_state)])
            .expect("append anchored state");
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(
                1,
                snapshot_ref.blob_ref.clone(),
                compute_snapshot_content_hash(snapshot_ref.blob.as_ref()),
            ))
            .expect("record snapshot anchor");
        backend
            .append_batch(&[append_account_state(2, &replayed_state)])
            .expect("append replay tail");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config))
        .build()
        .expect("kernel");
    kernel
        .cache
        .borrow_mut()
        .add(&snapshot_ref.blob_ref, snapshot_ref.blob.clone())
        .expect("seed cache-owned snapshot blob");

    kernel.start();

    {
        let cache = kernel.cache.borrow();
        let frames = cache
            .position_snapshot_bytes(&position.id)
            .expect("restored position snapshot");
        let account = cache
            .account_owned(&replayed_state.account_id)
            .expect("replayed account");

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_slice(), snapshot_ref.blob.as_ref());
        assert_eq!(account.events(), vec![replayed_state]);
    }

    assert_eq!(
        kernel.event_store().expect("event store").parent_run_id(),
        Some(parent_run_id)
    );
}

#[rstest]
fn kernel_start_replays_configured_run_without_recovered_parent() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let replay_run_id = "seed-run";
    let mut config = config_with(tmp.path().to_path_buf());
    config.replay_from_run_id = Some(replay_run_id.to_string());
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let position_id = PositionId::new("P-KERNEL-CONFIG-REPLAY-1");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::new("T-KERNEL-CONFIG-REPLAY-1")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    let position = Position::new(&instrument_any, fill.into());
    let mut snapshot_cache = Cache::default();
    let snapshot_ref = snapshot_cache
        .snapshot_position_encoded(&position)
        .expect("snapshot position");
    let anchored_state = cash_account_state_million_usd("100 USD", "0 USD", "100 USD");
    let replayed_state = cash_account_state_million_usd("200 USD", "0 USD", "200 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, replay_run_id))
            .expect("open replay source");
        backend
            .append_batch(&[append_account_state(1, &anchored_state)])
            .expect("append anchored state");
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(
                1,
                snapshot_ref.blob_ref.clone(),
                compute_snapshot_content_hash(snapshot_ref.blob.as_ref()),
            ))
            .expect("record snapshot anchor");
        backend
            .append_batch(&[append_account_state(2, &replayed_state)])
            .expect("append replay tail");
        backend.seal(RunStatus::Ended).expect("seal replay source");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");
    kernel
        .cache
        .borrow_mut()
        .add(&snapshot_ref.blob_ref, snapshot_ref.blob.clone())
        .expect("seed cache-owned snapshot blob");

    kernel.start();

    {
        let cache = kernel.cache.borrow();
        let frames = cache
            .position_snapshot_bytes(&position.id)
            .expect("restored position snapshot");
        let account = cache
            .account_owned(&replayed_state.account_id)
            .expect("replayed account");

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_slice(), snapshot_ref.blob.as_ref());
        assert_eq!(account.events(), vec![replayed_state]);
    }

    let event_store = kernel.event_store().expect("event store");
    assert_eq!(event_store.parent_run_id(), Some(replay_run_id));
    let opened_run_id = event_store
        .run_id()
        .expect("configured replay must still open a fresh run after restore")
        .to_string();

    kernel.dispose();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");
    let opened_manifest = manifests
        .iter()
        .find(|manifest| manifest.run_id == opened_run_id)
        .expect("opened run manifest");

    assert_eq!(
        opened_manifest.parent_run_id.as_deref(),
        Some(replay_run_id)
    );
}

#[rstest]
fn kernel_start_configured_replay_does_not_start_execution_clients() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let replay_run_id = "seed-run";
    let mut config = config_with(tmp.path().to_path_buf());
    config.replay_from_run_id = Some(replay_run_id.to_string());
    let replayed_state = cash_account_state_million_usd("200 USD", "0 USD", "200 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, replay_run_id))
            .expect("open replay source");
        backend
            .append_batch(&[append_account_state(1, &replayed_state)])
            .expect("append replay state");
        backend.seal(RunStatus::Ended).expect("seal replay source");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config))
        .build()
        .expect("kernel");
    {
        let stub_client = StubExecutionClient::new(
            ClientId::from("STUB"),
            AccountId::test_default(),
            Venue::test_default(),
            OmsType::Netting,
            None,
        );
        kernel
            .exec_engine
            .borrow_mut()
            .register_client(Box::new(stub_client))
            .expect("register stub client");
    }

    assert!(
        !kernel.exec_engine.borrow().check_connected(),
        "stub client must start disconnected",
    );

    kernel.start();

    {
        let cache = kernel.cache.borrow();
        let account = cache
            .account_owned(&replayed_state.account_id)
            .expect("replayed account");

        assert_eq!(account.events(), vec![replayed_state]);
    }

    assert!(kernel.is_event_store_replay());
    assert!(
        !kernel.exec_engine.borrow().check_connected(),
        "configured event-store replay must not start execution clients",
    );
    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_some(),
        "replay-only startup still opens a child run for inspection",
    );
}

#[rstest]
fn kernel_start_configured_replay_requires_load_state() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let replay_run_id = "healthy-seed-run";
    let mut config = config_with(tmp.path().to_path_buf());
    config.replay_from_run_id = Some(replay_run_id.to_string());
    let replayed_state = cash_account_state_million_usd("250 USD", "0 USD", "250 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, replay_run_id))
            .expect("open replay source");
        backend
            .append_batch(&[append_account_state(1, &replayed_state)])
            .expect("append replay state");
        backend.seal(RunStatus::Ended).expect("seal replay source");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_load_state(false)
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");

    kernel.start();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");

    assert!(
        kernel
            .cache
            .borrow()
            .account_owned(&replayed_state.account_id)
            .is_none()
    );
    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_none()
    );
    assert!(kernel.is_event_store_replay_configured());
    assert!(!kernel.is_event_store_replay());
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].run_id, replay_run_id);
    assert_eq!(manifests[0].status, RunStatus::Ended);
}

#[rstest]
fn kernel_start_configured_replay_overrides_recovered_parent() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let replay_run_id = "seed-run";
    let recovered_parent_run_id = "recovered-parent-run";
    let mut config = config_with(tmp.path().to_path_buf());
    config.replay_from_run_id = Some(replay_run_id.to_string());
    let parent_state = cash_account_state_million_usd("900 USD", "0 USD", "900 USD");
    let replayed_state = cash_account_state_million_usd("300 USD", "0 USD", "300 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, replay_run_id))
            .expect("open replay source");
        backend
            .append_batch(&[append_account_state(1, &replayed_state)])
            .expect("append replay state");
        backend.seal(RunStatus::Ended).expect("seal replay source");
    }

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(
                &config,
                instance_id,
                recovered_parent_run_id,
            ))
            .expect("open recovered parent source");
        backend
            .append_batch(&[append_account_state(1, &parent_state)])
            .expect("append parent state");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");

    kernel.start();

    {
        let cache = kernel.cache.borrow();
        let account = cache
            .account_owned(&replayed_state.account_id)
            .expect("replayed account");

        assert_eq!(account.events(), vec![replayed_state]);
    }

    let event_store = kernel.event_store().expect("event store");
    assert_eq!(event_store.parent_run_id(), Some(replay_run_id));
    let opened_run_id = event_store
        .run_id()
        .expect("configured replay must open a fresh run")
        .to_string();

    kernel.dispose();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");
    let opened_manifest = manifests
        .iter()
        .find(|manifest| manifest.run_id == opened_run_id)
        .expect("opened run manifest");
    let recovered_parent_manifest = manifests
        .iter()
        .find(|manifest| manifest.run_id == recovered_parent_run_id)
        .expect("recovered parent manifest");

    assert_eq!(
        opened_manifest.parent_run_id.as_deref(),
        Some(replay_run_id)
    );
    assert_eq!(
        recovered_parent_manifest.status,
        RunStatus::CrashedRecovered,
    );
}

#[rstest]
fn kernel_start_missing_configured_replay_run_does_not_open_new_run() {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let mut config = config_with(tmp.path().to_path_buf());
    config.replay_from_run_id = Some("missing-run".to_string());

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");

    kernel.start();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");

    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_none()
    );
    assert!(kernel.is_event_store_replay_configured());
    assert!(!kernel.is_event_store_replay());
    assert!(manifests.is_empty());
}

#[rstest]
#[case::load_state(true)]
#[case::skip_load_state(false)]
fn kernel_start_quarantined_configured_replay_run_does_not_open_new_run(#[case] load_state: bool) {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let replay_run_id = "quarantined-run";
    let mut config = config_with(tmp.path().to_path_buf());
    config.replay_from_run_id = Some(replay_run_id.to_string());
    let quarantined_state = cash_account_state_million_usd("100 USD", "0 USD", "100 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, replay_run_id))
            .expect("open quarantined source");
        backend
            .append_batch(&[append_account_state(1, &quarantined_state)])
            .expect("append quarantined state");
        backend
            .seal(RunStatus::Quarantined)
            .expect("seal quarantined source");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_load_state(load_state)
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");

    kernel.start();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");

    assert!(
        kernel
            .cache
            .borrow()
            .account_owned(&quarantined_state.account_id)
            .is_none()
    );
    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_none()
    );
    assert!(kernel.is_event_store_replay_configured());
    assert!(!kernel.is_event_store_replay());
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].run_id, replay_run_id);
    assert_eq!(manifests[0].status, RunStatus::Quarantined);
}

#[rstest]
#[case::missing_blob(false, false)]
#[case::hash_mismatch(true, true)]
fn kernel_start_restore_failure_does_not_open_new_run(
    #[case] seed_blob: bool,
    #[case] bad_hash: bool,
) {
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let config = config_with(tmp.path().to_path_buf());
    let parent_run_id = "parent-run";
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::new("T-KERNEL-RESTORE-FAILURE-1")),
        Some(PositionId::new("P-KERNEL-RESTORE-FAILURE-1")),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    let position = Position::new(&instrument_any, fill.into());
    let mut snapshot_cache = Cache::default();
    let snapshot_ref = snapshot_cache
        .snapshot_position_encoded(&position)
        .expect("snapshot position");
    let anchored_state = cash_account_state_million_usd("100 USD", "0 USD", "100 USD");
    let content_hash = if bad_hash {
        "blake3:bad".to_string()
    } else {
        compute_snapshot_content_hash(snapshot_ref.blob.as_ref())
    };

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, parent_run_id))
            .expect("open parent run");
        backend
            .append_batch(&[append_account_state(1, &anchored_state)])
            .expect("append anchored state");
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(
                1,
                snapshot_ref.blob_ref.clone(),
                content_hash,
            ))
            .expect("record snapshot anchor");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config.clone()))
        .build()
        .expect("kernel");

    if seed_blob {
        kernel
            .cache
            .borrow_mut()
            .add(&snapshot_ref.blob_ref, snapshot_ref.blob)
            .expect("seed cache-owned snapshot blob");
    }

    kernel.start();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");

    assert_eq!(
        kernel.event_store().expect("event store").parent_run_id(),
        Some(parent_run_id)
    );
    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_none()
    );
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].run_id, parent_run_id);
}

#[rstest]
fn kernel_start_restores_parent_cache_from_injected_database() {
    // A real process restart finds an empty in-memory cache; the snapshot blob must
    // travel back through Cache::load_snapshot_blob -> cache_general() ->
    // CacheDatabaseAdapter::load(). This test wires a stub adapter through the
    // kernel builder and asserts the restore succeeds without anyone pre-seeding
    // the cache.
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let config = config_with(tmp.path().to_path_buf());
    let parent_run_id = "parent-run";
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let position_id = PositionId::new("P-KERNEL-DB-RESTORE-1");
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::new("T-KERNEL-DB-RESTORE-1")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    let position = Position::new(&instrument_any, fill.into());
    let mut snapshot_cache = Cache::default();
    let snapshot_ref = snapshot_cache
        .snapshot_position_encoded(&position)
        .expect("snapshot position");
    let anchored_state = cash_account_state_million_usd("100 USD", "0 USD", "100 USD");
    let replayed_state = cash_account_state_million_usd("200 USD", "0 USD", "200 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, parent_run_id))
            .expect("open parent run");
        backend
            .append_batch(&[append_account_state(1, &anchored_state)])
            .expect("append anchored state");
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(
                1,
                snapshot_ref.blob_ref.clone(),
                compute_snapshot_content_hash(snapshot_ref.blob.as_ref()),
            ))
            .expect("record snapshot anchor");
        backend
            .append_batch(&[append_account_state(2, &replayed_state)])
            .expect("append replay tail");
    }

    let cache_database =
        StubCacheDatabase::with_blob(snapshot_ref.blob_ref.clone(), snapshot_ref.blob.clone());

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config))
        .with_cache_database(Box::new(cache_database))
        .build()
        .expect("kernel");

    assert!(
        kernel
            .cache
            .borrow()
            .position_snapshot_bytes(&position.id)
            .is_none(),
        "cache must not be pre-seeded with the snapshot blob",
    );

    kernel.start();

    {
        let cache = kernel.cache.borrow();
        let frames = cache
            .position_snapshot_bytes(&position.id)
            .expect("restored position snapshot");
        let account = cache
            .account_owned(&replayed_state.account_id)
            .expect("replayed account");

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].as_slice(), snapshot_ref.blob.as_ref());
        assert_eq!(account.events(), vec![replayed_state]);
    }

    assert_eq!(
        kernel.event_store().expect("event store").parent_run_id(),
        Some(parent_run_id)
    );
    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_some()
    );
}

#[rstest]
fn kernel_start_db_load_error_leaves_run_unopened() {
    // CacheDatabaseAdapter::load() can fail at boot (DB down, decode error). The
    // kernel must surface that as a refusal to open a fresh run, mirroring the
    // missing-blob and hash-mismatch cases.
    let _guard = lock_kernel_test();
    let tmp = TempDir::new().expect("tempdir");
    let instance_id = UUID4::new();
    let config = config_with(tmp.path().to_path_buf());
    let parent_run_id = "parent-run";
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::new("T-KERNEL-DB-LOAD-ERR-1")),
        Some(PositionId::new("P-KERNEL-DB-LOAD-ERR-1")),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::test_default()),
    );
    let position = Position::new(&instrument_any, fill.into());
    let mut snapshot_cache = Cache::default();
    let snapshot_ref = snapshot_cache
        .snapshot_position_encoded(&position)
        .expect("snapshot position");
    let anchored_state = cash_account_state_million_usd("100 USD", "0 USD", "100 USD");

    {
        let mut backend = RedbBackend::new(config.base_dir.clone());
        backend
            .open_run(running_manifest(&config, instance_id, parent_run_id))
            .expect("open parent run");
        backend
            .append_batch(&[append_account_state(1, &anchored_state)])
            .expect("append anchored state");
        backend
            .record_snapshot_anchor(SnapshotAnchor::new(
                1,
                snapshot_ref.blob_ref.clone(),
                compute_snapshot_content_hash(snapshot_ref.blob.as_ref()),
            ))
            .expect("record snapshot anchor");
    }

    let mut kernel = NautilusKernelBuilder::default()
        .with_instance_id(instance_id)
        .with_event_store(event_store_factory(config.clone()))
        .with_cache_database(Box::new(StubCacheDatabase::failing_load("db unavailable")))
        .build()
        .expect("kernel");

    kernel.start();

    let manifests =
        RedbBackend::list_runs(&config.base_dir, &instance_id.to_string()).expect("list runs");

    assert_eq!(
        kernel.event_store().expect("event store").parent_run_id(),
        Some(parent_run_id)
    );
    assert!(
        kernel
            .event_store()
            .expect("event store")
            .run_id()
            .is_none()
    );
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].run_id, parent_run_id);
}

#[rstest]
#[case::ignored("T-HISTORICAL-CLOSE", 1, None, 0)]
#[case::ignored_with_legacy_change("T-HISTORICAL-CLOSE", 1, Some(true), 0)]
#[case::ignored_with_mismatched_change("T-HISTORICAL-CLOSE", 1, Some(false), 0)]
#[case::ignored_reversal("T-HISTORICAL-CLOSE", 2, None, 0)]
#[case::applied("T-CURRENT", 1, None, 1)]
fn replay_persists_only_applied_position_fills(
    #[case] trade_id: &str,
    #[case] qty: u64,
    #[case] legacy_change_matches: Option<bool>,
    #[case] writes: usize,
) {
    let instrument = audusd_sim();
    let instrument_any = InstrumentAny::CurrencyPair(instrument.clone());
    let position_id = PositionId::from("P-REPLAY-PERSIST");
    let account_id = AccountId::test_default();

    let side = if qty == 1 {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id)
        .side(side)
        .quantity(Quantity::from(qty))
        .build();
    let submitted = TestOrderEventStubs::submitted(&order, account_id);
    order.apply(submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(&order, account_id, VenueOrderId::from("V-FRESH"));
    order.apply(accepted).unwrap();
    let mut fill: OrderFilled = TestOrderEventStubs::filled(
        &order,
        &instrument_any,
        Some(TradeId::from(trade_id)),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(account_id),
    )
    .into();
    fill.ts_event = UnixNanos::from(4);

    let mut historical_open = fill.clone();
    historical_open.client_order_id = ClientOrderId::from("O-HISTORICAL-OPEN");
    historical_open.trade_id = TradeId::from("T-HISTORICAL-OPEN");
    historical_open.event_id = UUID4::new();
    historical_open.order_side = OrderSide::Buy;
    historical_open.last_qty = Quantity::from(1);
    historical_open.ts_event = UnixNanos::from(1);
    let mut historical_close = historical_open.clone();
    historical_close.client_order_id = ClientOrderId::from("O-HISTORICAL-CLOSE");
    historical_close.trade_id = TradeId::from("T-HISTORICAL-CLOSE");
    historical_close.order_side = OrderSide::Sell;
    historical_close.event_id = UUID4::new();
    historical_close.ts_event = UnixNanos::from(2);
    let mut reopened = historical_open.clone();
    reopened.client_order_id = ClientOrderId::from("O-REOPEN");
    reopened.trade_id = TradeId::from("T-REOPEN");
    reopened.event_id = UUID4::new();
    reopened.ts_event = UnixNanos::from(3);
    let mut position = Position::new(&instrument_any, historical_open);
    position.try_apply(&historical_close).unwrap();
    position.try_apply(&reopened).unwrap();

    let mut cache = Cache::default();
    cache.add_instrument(instrument_any).unwrap();
    cache
        .add_position_without_order(&position, OmsType::Netting)
        .unwrap();
    cache
        .add_order(order, Some(position_id), None, false)
        .unwrap();
    let calls = Arc::new(Mutex::new((0, 0)));
    cache.set_database(Box::new(StubCacheDatabase {
        position_writes: Arc::clone(&calls),
        ..StubCacheDatabase::default()
    }));

    let encoded = encode_order_filled(&fill).unwrap();
    let topic = Topic::from("events.order.SIM");

    let entry = replay_entry(
        1,
        topic,
        Ustr::from(PAYLOAD_TYPE_ORDER_FILLED),
        encoded.payload,
        fill.ts_event,
        fill.ts_init,
    );

    if let Some(matches) = legacy_change_matches {
        let mut changed = PositionChanged::create(&position, &fill, UUID4::new(), fill.ts_init);
        if !matches {
            changed.last_qty = Quantity::from(3);
        }

        let encoded = encode_position_event(&PositionEvent::PositionChanged(changed)).unwrap();
        let changed_entry = replay_entry(
            2,
            Topic::from("events.position.SIM"),
            encoded.payload_type.unwrap(),
            encoded.payload,
            fill.ts_event,
            fill.ts_init,
        );
        let config = config_with(PathBuf::new());
        let mut backend = MemoryBackend::new();
        backend
            .open_run(running_manifest(
                &config,
                UUID4::new(),
                "legacy-position-change",
            ))
            .unwrap();
        backend
            .append_batch(&[
                AppendEntry::without_indices(entry),
                AppendEntry::without_indices(changed_entry),
            ])
            .unwrap();
        let result = replay_cache_snapshot_tail(&mut cache, &EventStoreReader::new(backend));
        if matches {
            let report = result.unwrap();
            assert_eq!((report.applied_entries, report.ignored_entries), (2, 0));
        } else {
            assert!(matches!(
                result.unwrap_err(),
                CacheReplayError::Apply { seq: 2, message, .. }
                    if message.contains("position change differs from the ignored fill")
            ));
        }
    } else {
        assert!(apply_cache_replay_entry(&mut cache, &entry).unwrap());
    }

    let order = cache.order_owned(&fill.client_order_id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.filled_qty(), fill.last_qty);
    assert_eq!(order.last_trade_id(), Some(fill.trade_id));
    assert_eq!(*calls.lock(), (0, writes));
    let recovered = cache.position_owned(&position_id).unwrap();

    if writes != 0 {
        position.try_apply(&fill).unwrap();
    }

    assert_eq!(recovered.events, position.events);
    assert_eq!(recovered.ts_last, position.ts_last);
}

#[rstest]
#[case::reconstruct(false, 1, None, None)]
#[case::already_persisted(true, 0, None, None)]
#[case::already_persisted_native_fee(true, 0, Some(true), None)]
#[case::covered_fill_without_position_id(true, 0, Some(false), None)]
#[case::mismatched_opening_commission(true, 0, None, Some((1, "opening commission differs")))]
#[case::mismatched_predecessor_notification(true, 0, None, Some((2, "change differs from the ignored fill")))]
#[case::mismatched_opening_notification(true, 0, None, Some((3, "opening differs from persisted flip")))]
fn replay_persists_legacy_flip_opening_once(
    #[case] persisted: bool,
    #[case] adds: usize,
    #[case] native_fee_has_position_id: Option<bool>,
    #[case] invalid_entry: Option<(u64, &str)>,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let position_id = PositionId::from("VENUE-NETTING-POSITION");
    assert!(!position_id.is_virtual());

    let fill = |id: &str, side, qty, ts: u64| {
        OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .position_id(position_id)
            .client_order_id(ClientOrderId::from(id))
            .venue_order_id(VenueOrderId::from(id))
            .trade_id(TradeId::from(id))
            .order_side(side)
            .last_qty(Quantity::from(qty))
            .ts_event(UnixNanos::from(ts))
            .build()
    };

    let historical_close = fill("CLOSE", OrderSide::Sell, 2_u64, 2);
    let mut prior = Position::new(&instrument, fill("OPEN", OrderSide::Buy, 2_u64, 1));
    prior.try_apply(&historical_close).unwrap();
    prior
        .try_apply(&fill("REOPEN", OrderSide::Buy, 1_u64, 3))
        .unwrap();
    let mut reversal = fill("SPREAD-LEG-REVERSAL", OrderSide::Sell, 2_u64, 4);
    reversal.trade_id = historical_close.trade_id;
    reversal.commission = Some(Money::from("0.01 USD"));
    reversal.ts_init = reversal.ts_event;
    let (closing, mut opening) = reversal
        .split_for_position_flip(prior.quantity, Some(position_id), UUID4::new())
        .unwrap();

    if native_fee_has_position_id.is_none() {
        opening.commission = if invalid_entry.is_some_and(|(seq, _)| seq == 1) {
            Some(Money::from("0.02 USD"))
        } else {
            reversal.commission
        };
    }

    let replacement = Position::new(&instrument, opening.clone());
    let mut changed = PositionChanged::create(&prior, &closing, UUID4::new(), UnixNanos::from(5));
    if invalid_entry.is_some_and(|(seq, _)| seq == 2) {
        changed.last_qty = Quantity::from(3);
    }

    let mut opened =
        PositionOpened::create(&replacement, &opening, UUID4::new(), UnixNanos::from(6));

    if invalid_entry.is_some_and(|(seq, _)| seq == 3) {
        opened.last_qty = Quantity::from(3);
    }

    let mut cache = Cache::default();
    cache.add_instrument(instrument).unwrap();
    cache
        .add_position_without_order(&prior, OmsType::Netting)
        .unwrap();
    let snapshot = cache.snapshot_position_encoded(&prior).unwrap();
    if persisted {
        cache
            .replace_position(&replacement, OmsType::Netting, false, false)
            .unwrap();
        cache.snapshot_position(&replacement).unwrap();
    }

    let config = config_with(PathBuf::new());
    let mut backend = MemoryBackend::new();
    backend
        .open_run(running_manifest(
            &config,
            UUID4::new(),
            "legacy-position-flip",
        ))
        .unwrap();

    if native_fee_has_position_id == Some(false) {
        reversal.position_id = None;
    }

    let encoded = encode_order_filled(&reversal).unwrap();
    let fill_entry = replay_entry(
        1,
        Topic::from("events.order.SIM"),
        Ustr::from(PAYLOAD_TYPE_ORDER_FILLED),
        encoded.payload,
        reversal.ts_event,
        reversal.ts_init,
    );
    backend
        .append_batch(&[AppendEntry::without_indices(fill_entry)])
        .unwrap();
    backend
        .record_snapshot_anchor(SnapshotAnchor::new(
            1,
            snapshot.blob_ref,
            compute_snapshot_content_hash(&snapshot.blob),
        ))
        .unwrap();

    let tail = [
        (changed.ts_init, PositionEvent::PositionChanged(changed)),
        (
            opened.ts_init,
            PositionEvent::PositionOpened(opened.clone()),
        ),
    ]
    .into_iter()
    .filter(|(_, event)| {
        !(native_fee_has_position_id.is_some() || invalid_entry.is_some_and(|(seq, _)| seq == 1))
            || matches!(event, PositionEvent::PositionOpened(_))
    })
    .enumerate()
    .map(|(index, (ts_init, event))| {
        let encoded = encode_position_event(&event).unwrap();
        let entry = replay_entry(
            index as u64 + 2,
            Topic::from("events.position.SIM"),
            encoded.payload_type.unwrap(),
            encoded.payload,
            reversal.ts_event,
            ts_init,
        );
        AppendEntry::without_indices(entry)
    })
    .collect::<Vec<_>>();

    backend.append_batch(&tail).unwrap();
    let writes = Arc::new(Mutex::new((0, 0)));
    cache.set_database(Box::new(StubCacheDatabase {
        position_writes: Arc::clone(&writes),
        ..StubCacheDatabase::default()
    }));

    let result = replay_cache_snapshot_tail(&mut cache, &EventStoreReader::new(backend));

    let recovered = cache.position_owned(&position_id).unwrap();

    if !persisted {
        opening.event_id = opened.event_id;
    }

    assert_eq!(*writes.lock(), (adds, 0));
    assert_eq!(
        cache.position_snapshot_count(&position_id),
        1 + usize::from(persisted)
    );
    assert_eq!(recovered.events, vec![opening]);

    let replay_count = if persisted {
        1
    } else {
        prior.replay_events.len() + 1
    };

    assert_eq!(recovered.replay_events.len(), replay_count);
    assert_eq!(recovered.quantity, replacement.quantity);
    assert_eq!(recovered.ts_last, replacement.ts_last);
    assert!(!recovered.requires_replay_state());

    if let Some((expected_seq, expected_error)) = invalid_entry {
        assert!(matches!(
            result.unwrap_err(),
            CacheReplayError::Apply { seq, message, .. }
                if seq == expected_seq && message.contains(expected_error)
        ));
    } else {
        let report = result.unwrap();
        assert_eq!(
            (report.applied_entries, report.ignored_entries),
            (tail.len(), 0)
        );
    }
}

fn replay_entry(
    seq: u64,
    topic: Topic,
    payload_type: Ustr,
    payload: Bytes,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> EventStoreEntry {
    let headers = Headers::empty();

    EventStoreEntry::new(
        compute_entry_hash(
            seq,
            ts_event,
            ts_init,
            topic.as_ref(),
            payload_type.as_str(),
            &payload,
            &headers,
        ),
        seq,
        headers,
        topic,
        payload_type,
        payload,
        ts_event,
        ts_init,
    )
}

#[derive(Default)]
struct StubCacheDatabase {
    general: AHashMap<String, Bytes>,
    load_error: Option<String>,
    position_writes: Arc<Mutex<(usize, usize)>>,
}

impl StubCacheDatabase {
    fn with_blob(blob_ref: String, blob: Bytes) -> Self {
        let mut general = AHashMap::new();
        general.insert(blob_ref, blob);
        Self {
            general,
            ..Self::default()
        }
    }

    fn failing_load(message: &str) -> Self {
        Self {
            load_error: Some(message.to_string()),
            ..Self::default()
        }
    }
}

#[async_trait::async_trait]
impl CacheDatabaseAdapter for StubCacheDatabase {
    fn close(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn flush(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn load_all(&self) -> anyhow::Result<CacheMap> {
        Ok(CacheMap::default())
    }

    fn load(&self) -> anyhow::Result<AHashMap<String, Bytes>> {
        if let Some(message) = &self.load_error {
            anyhow::bail!("{message}");
        }
        Ok(self.general.clone())
    }

    async fn load_currencies(&self) -> anyhow::Result<AHashMap<Ustr, Currency>> {
        Ok(AHashMap::new())
    }

    async fn load_instruments(&self) -> anyhow::Result<AHashMap<InstrumentId, InstrumentAny>> {
        Ok(AHashMap::new())
    }

    async fn load_instrument_closes(
        &self,
    ) -> anyhow::Result<AHashMap<InstrumentId, InstrumentClose>> {
        Ok(AHashMap::new())
    }

    async fn load_synthetics(&self) -> anyhow::Result<AHashMap<InstrumentId, SyntheticInstrument>> {
        Ok(AHashMap::new())
    }

    async fn load_accounts(&self) -> anyhow::Result<AHashMap<AccountId, AccountAny>> {
        Ok(AHashMap::new())
    }

    async fn load_orders(&self) -> anyhow::Result<AHashMap<ClientOrderId, OrderAny>> {
        Ok(AHashMap::new())
    }

    async fn load_positions(&self) -> anyhow::Result<AHashMap<PositionId, Position>> {
        Ok(AHashMap::new())
    }

    fn load_index_order_position(&self) -> anyhow::Result<AHashMap<ClientOrderId, PositionId>> {
        Ok(AHashMap::new())
    }

    fn load_index_order_client(&self) -> anyhow::Result<AHashMap<ClientOrderId, ClientId>> {
        Ok(AHashMap::new())
    }

    async fn load_currency(&self, _code: &Ustr) -> anyhow::Result<Option<Currency>> {
        Ok(None)
    }

    async fn load_instrument(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<InstrumentAny>> {
        Ok(None)
    }

    async fn load_synthetic(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Option<SyntheticInstrument>> {
        Ok(None)
    }

    async fn load_account(&self, _account_id: &AccountId) -> anyhow::Result<Option<AccountAny>> {
        Ok(None)
    }

    async fn load_order(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderAny>> {
        Ok(None)
    }

    async fn load_position(&self, _position_id: &PositionId) -> anyhow::Result<Option<Position>> {
        Ok(None)
    }

    fn load_actor(&self, _actor_id: &ActorId) -> anyhow::Result<AHashMap<String, Bytes>> {
        Ok(AHashMap::new())
    }

    fn load_strategy(&self, _strategy_id: &StrategyId) -> anyhow::Result<AHashMap<String, Bytes>> {
        Ok(AHashMap::new())
    }

    fn load_signals(&self, _name: &str) -> anyhow::Result<Vec<Signal>> {
        Ok(Vec::new())
    }

    fn load_custom_data(&self, _data_type: &DataType) -> anyhow::Result<Vec<CustomData>> {
        Ok(Vec::new())
    }

    fn load_order_snapshot(
        &self,
        _client_order_id: &ClientOrderId,
    ) -> anyhow::Result<Option<OrderSnapshot>> {
        Ok(None)
    }

    fn load_position_snapshot(
        &self,
        _position_id: &PositionId,
    ) -> anyhow::Result<Option<PositionSnapshot>> {
        Ok(None)
    }

    fn load_quotes(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<QuoteTick>> {
        Ok(Vec::new())
    }

    fn load_trades(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<TradeTick>> {
        Ok(Vec::new())
    }

    fn load_funding_rates(
        &self,
        _instrument_id: &InstrumentId,
    ) -> anyhow::Result<Vec<FundingRateUpdate>> {
        Ok(Vec::new())
    }

    fn load_bars(&self, _instrument_id: &InstrumentId) -> anyhow::Result<Vec<Bar>> {
        Ok(Vec::new())
    }

    fn add(&self, _key: String, _value: Bytes) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_currency(&self, _currency: &Currency) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_instrument(&self, _instrument: &InstrumentAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_instrument_close(&self, _close: &InstrumentClose) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_synthetic(&self, _synthetic: &SyntheticInstrument) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_account(&self, _account: &AccountAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_order(&self, _order: &OrderAny, _client_id: Option<ClientId>) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_order_snapshot(&self, _snapshot: &OrderSnapshot) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_position(&self, _position: &Position) -> anyhow::Result<()> {
        self.position_writes.lock().0 += 1;
        Ok(())
    }

    fn add_position_snapshot(&self, _snapshot: &PositionSnapshot) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_order_book(&self, _order_book: &OrderBook) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_signal(&self, _signal: &Signal) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_custom_data(&self, _data: &CustomData) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_funding_rate(&self, _funding_rate: &FundingRateUpdate) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_greeks(&self, _greeks: &GreeksData) -> anyhow::Result<()> {
        Ok(())
    }

    fn add_yield_curve(&self, _yield_curve: &YieldCurve) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_actor(&self, _actor_id: &ActorId) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_strategy(&self, _component_id: &StrategyId) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_order(&self, _client_order_id: &ClientOrderId) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_position(&self, _position_id: &PositionId) -> anyhow::Result<()> {
        Ok(())
    }

    fn delete_account_event(&self, _account_id: &AccountId, _event_id: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn index_venue_order_id(
        &self,
        _client_order_id: ClientOrderId,
        _venue_order_id: VenueOrderId,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn index_order_position(
        &self,
        _client_order_id: ClientOrderId,
        _position_id: PositionId,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_actor(
        &self,
        _actor_id: &ActorId,
        _state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_strategy(
        &self,
        _strategy_id: &StrategyId,
        _state: &AHashMap<String, Bytes>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_account(&self, _account: &AccountAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_order(&self, _order_event: &OrderEventAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn update_position(&self, _position: &Position) -> anyhow::Result<()> {
        self.position_writes.lock().1 += 1;
        Ok(())
    }

    fn snapshot_order_state(&self, _order: &OrderAny) -> anyhow::Result<()> {
        Ok(())
    }

    fn snapshot_position_state(
        &self,
        _position: &Position,
        _ts_snapshot: UnixNanos,
        _unrealized_pnl: Option<Money>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn heartbeat(&self, _timestamp: UnixNanos) -> anyhow::Result<()> {
        Ok(())
    }
}
