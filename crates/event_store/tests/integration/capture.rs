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

//! Integration tests for the bus capture adapter against a real `MessageBus` and the
//! production [`EventStoreWriter`] over a shared [`MemoryBackend`].
//!
//! Exercises the SPEC's "capture before fanout" contract end-to-end with the Phase 6
//! representative samples: a command (`SubmitOrder`), a generated event (`OrderFilled`),
//! and a raw venue report (`OrderStatusReport`).

use std::{
    any::Any,
    cell::RefCell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use indexmap::IndexMap;
use nautilus_common::{
    messages::{
        data::{DataResponse, DataResponseEnvelope, QuotesResponse},
        execution::{SubmitOrder, TradingCommand},
    },
    msgbus::{
        self, BusTap, Endpoint, MStr, MessageBus, MessagingSwitchboard, ShareableMessageHandler,
        TypedHandler,
    },
};
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_static};
use nautilus_event_store::{
    AppendEntry, BusCaptureAdapter, EncoderRegistry, EntryDraft, EventStore, EventStoreEntry,
    EventStoreError, EventStoreWriter, HaltCallback, Headers, IndexKind, MemoryBackend,
    RegisteredComponents, RunManifest, RunStatus, ScanDirection, Topic, WriterConfig,
    default_registry, noop_halt,
};
use nautilus_model::{
    enums::{
        AccountType, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce,
    },
    events::{
        AccountState, OrderEventAny, OrderFilled,
        order::spec::{OrderFilledSpec, OrderInitializedSpec},
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId,
        TraderId, VenueOrderId,
    },
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, Money, Price, Quantity},
};
use parking_lot::Mutex;
use rstest::rstest;
use ustr::Ustr;

const INSTANCE_ID: &str = "trader-001";

fn manifest(run_id: &str) -> RunManifest {
    RunManifest {
        run_id: run_id.to_string(),
        parent_run_id: None,
        instance_id: INSTANCE_ID.to_string(),
        binary_hash: "deadbeef".to_string(),
        schema_version: 1,
        crate_versions: "feedface".to_string(),
        feature_flags: Vec::new(),
        adapter_versions: IndexMap::new(),
        config_hash: "cafebabe".to_string(),
        registered_components: RegisteredComponents::default(),
        seed: None,
        start_ts_init: UnixNanos::from(0),
        end_ts_init: None,
        high_watermark: 0,
        status: RunStatus::Running,
    }
}

/// Wraps `MemoryBackend` so the writer thread and the test thread can read the same
/// backend instance.
#[derive(Debug)]
struct SharedMemory(Arc<Mutex<MemoryBackend>>);

impl EventStore for SharedMemory {
    fn open_run(&mut self, _: RunManifest) -> Result<(), EventStoreError> {
        unreachable!("test wrapper does not forward open_run")
    }

    fn append_batch(&mut self, entries: &[AppendEntry]) -> Result<u64, EventStoreError> {
        self.0.lock().append_batch(entries)
    }

    fn scan_range(
        &self,
        from: u64,
        to: u64,
        direction: ScanDirection,
    ) -> Result<Vec<EventStoreEntry>, EventStoreError> {
        self.0.lock().scan_range(from, to, direction)
    }

    fn scan_seq(&self, seq: u64) -> Result<Option<EventStoreEntry>, EventStoreError> {
        self.0.lock().scan_seq(seq)
    }

    fn lookup(&self, kind: IndexKind, key: &str) -> Result<Option<u64>, EventStoreError> {
        self.0.lock().lookup(kind, key)
    }

    fn iter_index_keys(&self, kind: IndexKind) -> Result<Vec<(String, u64)>, EventStoreError> {
        self.0.lock().iter_index_keys(kind)
    }

    fn seal(&mut self, status: RunStatus) -> Result<(), EventStoreError> {
        self.0.lock().seal(status)
    }

    fn manifest(&self) -> Result<RunManifest, EventStoreError> {
        self.0.lock().manifest()
    }

    fn high_watermark(&self) -> Result<u64, EventStoreError> {
        self.0.lock().high_watermark()
    }
}

fn writer_with_open_run(
    run_id: &str,
    halt: HaltCallback,
) -> (Arc<EventStoreWriter>, Arc<Mutex<MemoryBackend>>) {
    let backend_arc: Arc<Mutex<MemoryBackend>> = Arc::new(Mutex::new(MemoryBackend::new()));
    backend_arc
        .lock()
        .open_run(manifest(run_id))
        .expect("open run");

    let wrapper = SharedMemory(Arc::clone(&backend_arc));
    let writer = EventStoreWriter::spawn(
        Box::new(wrapper),
        get_atomic_clock_static(),
        halt,
        WriterConfig::default(),
    )
    .expect("spawn");
    (Arc::new(writer), backend_arc)
}

fn drain(writer: &Arc<EventStoreWriter>, target_hwm: u64) {
    let start = Instant::now();
    let deadline = Duration::from_secs(30);
    while writer.high_watermark() < target_hwm && start.elapsed() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        writer.high_watermark() >= target_hwm,
        "writer high_watermark {} did not reach {target_hwm} within {:?}",
        writer.high_watermark(),
        deadline,
    );
}

/// Makes a [`SubmitOrder`] command suitable for a representative-end-to-end capture.
fn make_submit_order(client_order_id: ClientOrderId) -> SubmitOrder {
    let order_init = OrderInitializedSpec::builder()
        .instrument_id(InstrumentId::from("ETHUSDT-PERP.BINANCE"))
        .client_order_id(client_order_id)
        .quantity(Quantity::from("1"))
        .time_in_force(TimeInForce::Gtc)
        .ts_event(UnixNanos::from(1))
        .ts_init(UnixNanos::from(2))
        .build();
    SubmitOrder::new(
        TraderId::from("TRADER-001"),
        Some(ClientId::from("BINANCE")),
        StrategyId::from("S-001"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        client_order_id,
        order_init,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(3),
        None, // correlation_id
        None, // causation_id
    )
}

fn make_order_filled(client_order_id: ClientOrderId, venue_order_id: VenueOrderId) -> OrderFilled {
    OrderFilledSpec::builder()
        .instrument_id(InstrumentId::from("ETHUSDT-PERP.BINANCE"))
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(AccountId::from("BINANCE-001"))
        .trade_id(TradeId::from("T-9999"))
        .last_qty(Quantity::from("1"))
        .last_px(Price::from("100.00"))
        .currency(Currency::USDT())
        .ts_event(UnixNanos::from(10))
        .ts_init(UnixNanos::from(11))
        .commission(Money::new(0.10, Currency::USDT()))
        .build()
}

fn make_order_status_report(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> OrderStatusReport {
    OrderStatusReport::new(
        AccountId::from("BINANCE-001"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        Some(client_order_id),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1"),
        Quantity::from("1"),
        UnixNanos::from(20),
        UnixNanos::from(21),
        UnixNanos::from(22),
        Some(UUID4::new()),
    )
}

#[rstest]
fn end_to_end_capture_writes_command_event_and_report() {
    // Construct a real MessageBus on this thread so capture runs in the same
    // single-threaded environment the kernel uses; the writer still owns its dedicated
    // I/O thread.
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();

    let (writer, backend_arc) = writer_with_open_run("run-capture-e2e", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = BusCaptureAdapter::new(Arc::clone(&writer), registry, noop_halt());

    let client_order_id = ClientOrderId::from("O-20260510-000001");
    let venue_order_id = VenueOrderId::from("V-12345");

    // Capture the command first, emulating the kernel's send-side dispatch wrapper.
    let cmd = make_submit_order(client_order_id);
    let captured_cmd = adapter
        .capture::<SubmitOrder>(
            Topic::from("exec.command.SubmitOrder"),
            &cmd,
            Headers::empty(),
            cmd.ts_init,
        )
        .expect("capture cmd");
    assert!(captured_cmd, "command must be allow-listed");

    // Capture the generated event, emulating the publish-side wrapper.
    let event = make_order_filled(client_order_id, venue_order_id);
    let captured_event = adapter
        .capture::<OrderFilled>(
            Topic::from("events.order.OrderFilled.S-001"),
            &event,
            Headers::empty(),
            event.ts_init,
        )
        .expect("capture event");
    assert!(captured_event, "event must be allow-listed");

    // Capture the raw venue report, emulating the reconciliation publish boundary.
    let report = make_order_status_report(client_order_id, venue_order_id);
    let captured_report = adapter
        .capture::<OrderStatusReport>(
            Topic::from("reports.OrderStatusReport.BINANCE"),
            &report,
            Headers::empty(),
            report.ts_init,
        )
        .expect("capture report");
    assert!(captured_report, "report must be allow-listed");

    drain(&writer, 3);

    let backend = backend_arc.lock();

    let cmd_entry = backend.scan_seq(1).expect("scan").expect("present");
    assert_eq!(cmd_entry.payload_type.as_str(), "SubmitOrder");
    assert_eq!(cmd_entry.topic.as_ref(), "exec.command.SubmitOrder");
    assert_eq!(cmd_entry.ts_init, cmd.ts_init);

    let event_entry = backend.scan_seq(2).expect("scan").expect("present");
    assert_eq!(event_entry.payload_type.as_str(), "OrderFilled");
    assert_eq!(event_entry.topic.as_ref(), "events.order.OrderFilled.S-001");

    let report_entry = backend.scan_seq(3).expect("scan").expect("present");
    assert_eq!(report_entry.payload_type.as_str(), "OrderStatusReport");
    assert_eq!(
        report_entry.topic.as_ref(),
        "reports.OrderStatusReport.BINANCE"
    );

    // Sidecar indices must point at the entries that mentioned each id; the command's
    // entry is the earliest mention of the client order id, and the event's entry is
    // the earliest mention of the venue order id.
    let by_client = backend
        .lookup(IndexKind::ClientOrderId, client_order_id.as_str())
        .expect("lookup")
        .expect("indexed");
    assert_eq!(
        by_client, 1,
        "client_order_id index must point at the command"
    );
    let by_venue = backend
        .lookup(IndexKind::VenueOrderId, venue_order_id.as_str())
        .expect("lookup")
        .expect("indexed");
    assert_eq!(by_venue, 2, "venue_order_id index must point at the event");

    // Hashes survive a round trip through the backend.
    for entry in [&cmd_entry, &event_entry, &report_entry] {
        assert_eq!(entry.recompute_hash(), entry.entry_hash);
    }

    drop(backend);
    drop(adapter);

    // Recover the writer from the Arc so we can close it cleanly.
    let writer = Arc::try_unwrap(writer).expect("sole writer reference");
    let final_hwm = writer.close(run_ended_draft()).expect("close writer");
    assert_eq!(final_hwm, 4, "three captured entries plus RunEnded");

    let backend = backend_arc.lock();
    let manifest = backend.manifest().expect("manifest");
    assert_eq!(manifest.status, RunStatus::Ended);
    assert_eq!(manifest.high_watermark, 4);
}

#[rstest]
fn capture_dedups_order_event_across_dispatch_hops() {
    // The execution engine sends the same OrderEventAny to the portfolio endpoint and
    // publishes it on the strategy topic; both boundaries reach the tap. The log must
    // record the event once or tail replay aborts on OrderError::DuplicateFill.
    let (writer, backend_arc) = writer_with_open_run("run-capture-dedup", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = BusCaptureAdapter::new(Arc::clone(&writer), registry, noop_halt());

    let fill = make_order_filled(
        ClientOrderId::from("O-20260510-000002"),
        VenueOrderId::from("V-12346"),
    );
    let event = OrderEventAny::Filled(fill);

    let first = adapter
        .capture::<OrderEventAny>(
            Topic::from("Portfolio.update_order"),
            &event,
            Headers::empty(),
            UnixNanos::from(11),
        )
        .expect("first capture");
    let second = adapter
        .capture::<OrderEventAny>(
            Topic::from("events.order.S-001"),
            &event,
            Headers::empty(),
            UnixNanos::from(11),
        )
        .expect("second capture");

    assert!(first, "first dispatch hop must capture");
    assert!(!second, "second dispatch hop must dedup on event identity");

    // A distinct event still captures.
    let other_fill = make_order_filled(
        ClientOrderId::from("O-20260510-000003"),
        VenueOrderId::from("V-12347"),
    );
    let captured_other = adapter
        .capture::<OrderEventAny>(
            Topic::from("events.order.S-001"),
            &OrderEventAny::Filled(other_fill),
            Headers::empty(),
            UnixNanos::from(12),
        )
        .expect("third capture");
    assert!(captured_other, "distinct event identity must capture");

    drain(&writer, 2);

    let backend = backend_arc.lock();
    assert_eq!(backend.high_watermark().expect("hwm"), 2);

    let entry = backend.scan_seq(1).expect("scan").expect("present");
    assert_eq!(entry.payload_type.as_str(), "OrderFilled");
    assert_eq!(
        entry.topic.as_ref(),
        "Portfolio.update_order",
        "first dispatch hop wins the captured topic"
    );
}

#[rstest]
fn capture_skips_messages_outside_the_allow_list() {
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();

    let (writer, _backend) = writer_with_open_run("run-capture-deny", noop_halt());
    let registry = Arc::new(EncoderRegistry::new());
    let adapter = BusCaptureAdapter::new(Arc::clone(&writer), registry, noop_halt());

    // Empty registry: every type is out-of-list, so capture must report `false` rather
    // than surfacing an error. This is the contract that lets the adapter sit on dispatch
    // paths that mix state-affecting and non-state-affecting traffic.
    let cmd = make_submit_order(ClientOrderId::from("O-deny"));
    let captured = adapter
        .capture::<SubmitOrder>(
            Topic::from("exec.command.SubmitOrder"),
            &cmd,
            Headers::empty(),
            cmd.ts_init,
        )
        .expect("capture");
    assert!(!captured);
    assert_eq!(writer.high_watermark(), 0);
}

#[rstest]
fn captured_entry_observed_before_bus_subscriber_dispatch() {
    // Demonstrates the dispatch-boundary ordering contract: the writer high-watermark
    // for the captured entry advances before the bus dispatches to a downstream
    // subscriber. Modeled by capturing first, then publishing, with a subscriber that
    // records the writer's high-watermark at handler-invocation time.
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();

    let (writer, _backend) = writer_with_open_run("run-capture-order", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = BusCaptureAdapter::new(Arc::clone(&writer), registry, noop_halt());

    let observed_hwm: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let observed_for_handler = Arc::clone(&observed_hwm);
    let writer_for_handler = Arc::clone(&writer);
    let handler = ShareableMessageHandler::from_typed(move |_msg: &SubmitOrder| {
        *observed_for_handler.lock() = Some(writer_for_handler.high_watermark());
    });

    msgbus::subscribe_any("exec.command.*".into(), handler, Some(0));

    let cmd = make_submit_order(ClientOrderId::from("O-ordering"));
    adapter
        .capture::<SubmitOrder>(
            Topic::from("exec.command.SubmitOrder"),
            &cmd,
            Headers::empty(),
            cmd.ts_init,
        )
        .expect("capture");
    drain(&writer, 1);

    msgbus::publish_any("exec.command.SubmitOrder".into(), &cmd);

    let observed = (*observed_hwm.lock()).unwrap_or_default();
    assert!(
        observed >= 1,
        "downstream subscriber observed hwm {observed} but expected the captured entry's seq",
    );
}

fn run_ended_draft() -> EntryDraft {
    EntryDraft {
        headers: Headers::empty(),
        topic: Topic::from("run.lifecycle.RunEnded"),
        payload_type: Ustr::from("RunEnded"),
        payload: Bytes::new(),
        ts_init: UnixNanos::from(99_999),
        index_keys: Vec::new(),
    }
}

/// Minimal [`BusTap`] that forwards every publish to a [`BusCaptureAdapter`].
///
/// Mirrors the kernel's tap so tests can exercise `publish_any -> tap -> writer`
/// without pulling in the kernel lifecycle.
struct AdapterTap {
    adapter: Arc<BusCaptureAdapter>,
}

impl BusTap for AdapterTap {
    fn on_publish(&self, topic: MStr<msgbus::Topic>, message: &dyn Any) {
        let _ = self
            .adapter
            .capture_any(topic, message, Headers::empty(), UnixNanos::from(0));
    }

    fn on_send(&self, _endpoint: MStr<Endpoint>, _message: &dyn Any) {}
}

fn make_fill_report_for_capture(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
) -> FillReport {
    FillReport::new(
        AccountId::from("BINANCE-001"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        venue_order_id,
        TradeId::from("T-77"),
        OrderSide::Buy,
        Quantity::from("1"),
        Price::from("100.00"),
        Money::new(0.10, Currency::USDT()),
        LiquiditySide::Taker,
        Some(client_order_id),
        None,
        UnixNanos::from(30),
        UnixNanos::from(31),
        Some(UUID4::new()),
    )
}

fn make_position_status_report_for_capture() -> PositionStatusReport {
    PositionStatusReport::new(
        AccountId::from("BINANCE-001"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        PositionSide::Long,
        Quantity::from("1"),
        UnixNanos::from(40),
        UnixNanos::from(41),
        Some(UUID4::new()),
        Some(PositionId::from("P-1")),
        None,
    )
}

#[rstest]
fn raw_report_topics_capture_via_publish_any() {
    // The execution engine publishes raw venue reports on the
    // `reconciliation.raw.*` topics before reconciliation mutates local state.
    // Each topic must produce a captured entry whose payload decodes back to the
    // original report. Replay treats these raw inputs as forensic records; it
    // applies the synthesized events captured later rather than running reconciliation.
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();

    let (writer, backend_arc) = writer_with_open_run("run-capture-raw-reports", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = Arc::new(BusCaptureAdapter::new(
        Arc::clone(&writer),
        registry,
        noop_halt(),
    ));
    let tap: Rc<dyn BusTap> = Rc::new(AdapterTap {
        adapter: Arc::clone(&adapter),
    });
    msgbus::set_bus_tap(tap);

    let client_order_id = ClientOrderId::from("O-raw-1");
    let venue_order_id = VenueOrderId::from("V-raw-1");

    let order_report = make_order_status_report(client_order_id, venue_order_id);
    msgbus::publish_any(
        MessagingSwitchboard::reconciliation_raw_order_status_report_topic(),
        &order_report,
    );

    let fill_report = make_fill_report_for_capture(client_order_id, venue_order_id);
    msgbus::publish_any(
        MessagingSwitchboard::reconciliation_raw_fill_report_topic(),
        &fill_report,
    );

    let position_report = make_position_status_report_for_capture();
    msgbus::publish_any(
        MessagingSwitchboard::reconciliation_raw_position_status_report_topic(),
        &position_report,
    );

    drain(&writer, 3);

    let backend = backend_arc.lock();

    assert_eq!(
        backend.high_watermark().expect("hwm"),
        3,
        "exactly three raw reports must have been captured",
    );
    assert!(
        backend.scan_seq(4).expect("scan").is_none(),
        "no extra entries beyond the three raw reports",
    );

    let order_entry = backend.scan_seq(1).expect("scan").expect("present");
    assert_eq!(
        order_entry.payload_type.as_str(),
        "OrderStatusReport",
        "raw OrderStatusReport must keep its bare-type payload tag",
    );
    assert_eq!(
        order_entry.topic.as_ref(),
        "reconciliation.raw.OrderStatusReport",
    );
    let decoded_order: OrderStatusReport =
        rmp_serde::from_slice(&order_entry.payload).expect("decode order");
    assert_eq!(decoded_order, order_report);

    let fill_entry = backend.scan_seq(2).expect("scan").expect("present");
    assert_eq!(fill_entry.payload_type.as_str(), "FillReport");
    assert_eq!(fill_entry.topic.as_ref(), "reconciliation.raw.FillReport");
    let decoded_fill: FillReport = rmp_serde::from_slice(&fill_entry.payload).expect("decode fill");
    assert_eq!(decoded_fill, fill_report);

    let position_entry = backend.scan_seq(3).expect("scan").expect("present");
    assert_eq!(position_entry.payload_type.as_str(), "PositionStatusReport");
    assert_eq!(
        position_entry.topic.as_ref(),
        "reconciliation.raw.PositionStatusReport",
    );
    let decoded_position: PositionStatusReport =
        rmp_serde::from_slice(&position_entry.payload).expect("decode position");
    assert_eq!(decoded_position, position_report);

    drop(backend);
    msgbus::clear_bus_tap();
    drop(adapter);
    let writer = Arc::try_unwrap(writer).expect("sole writer reference");
    let _ = writer.close(run_ended_draft()).expect("close writer");
}

#[rstest]
fn default_registry_extracts_headers_from_submit_order_fields() {
    // The bus tap reads headers off the typed message via the registry; the default
    // registry must wire a per-type extractor that surfaces both correlation_id and
    // causation_id so forensics scans inherit the same chain and lineage edge the
    // strategy populated at the minting site.
    let registry = default_registry();
    let correlation = UUID4::new();
    let caused = UUID4::new();
    let mut cmd = make_submit_order(ClientOrderId::from("O-headers"));
    cmd.correlation_id = Some(correlation);
    cmd.causation_id = Some(caused);

    let headers = registry
        .headers_for_any(&cmd as &dyn Any)
        .expect("registered");
    assert_eq!(headers.correlation_id, Some(correlation));
    assert_eq!(headers.causation_id, Some(caused));
}

#[rstest]
fn default_registry_unwraps_trading_command_envelope_headers() {
    // Production code reaches the tap as TradingCommand, not the bare command type;
    // the wrapper extractor must dispatch by variant so the captured entry carries the
    // inner command's headers rather than an empty default.
    let registry = default_registry();
    let correlation = UUID4::new();
    let caused = UUID4::new();
    let mut cmd = make_submit_order(ClientOrderId::from("O-tc-headers"));
    cmd.correlation_id = Some(correlation);
    cmd.causation_id = Some(caused);
    let envelope = TradingCommand::SubmitOrder(cmd);

    let headers = registry
        .headers_for_any(&envelope as &dyn Any)
        .expect("registered");
    assert_eq!(headers.correlation_id, Some(correlation));
    assert_eq!(headers.causation_id, Some(caused));
}

/// Bus tap that mirrors the kernel's [`EventStoreBusTap`]: it consults the registry to
/// derive headers per-message rather than passing [`Headers::empty`].
struct HeadersAwareAdapterTap {
    adapter: Arc<BusCaptureAdapter>,
    registry: Arc<EncoderRegistry>,
}

impl BusTap for HeadersAwareAdapterTap {
    fn on_publish(&self, topic: MStr<msgbus::Topic>, message: &dyn Any) {
        let headers = self
            .registry
            .headers_for_any(message)
            .unwrap_or_else(Headers::empty);
        let _ = self
            .adapter
            .capture_any(topic, message, headers, UnixNanos::from(0));
    }

    fn on_send(&self, endpoint: MStr<Endpoint>, message: &dyn Any) {
        let headers = self
            .registry
            .headers_for_any(message)
            .unwrap_or_else(Headers::empty);
        let topic = Topic::from(*endpoint);
        let _ = self
            .adapter
            .capture_any(topic, message, headers, UnixNanos::from(0));
    }

    fn on_response(&self, _correlation_id: &UUID4, message: &dyn Any) {
        let headers = self
            .registry
            .headers_for_any(message)
            .unwrap_or_else(Headers::empty);
        let topic = MessagingSwitchboard::data_response_topic();
        let _ = self
            .adapter
            .capture_any(topic, message, headers, UnixNanos::from(0));
    }
}

#[rstest]
fn account_state_endpoint_and_topic_capture_once() {
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();
    let (writer, backend) = writer_with_open_run("run-account-two-hops", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = Arc::new(BusCaptureAdapter::new(
        Arc::clone(&writer),
        Arc::clone(&registry),
        noop_halt(),
    ));
    msgbus::set_bus_tap(Rc::new(HeadersAwareAdapterTap {
        adapter: Arc::clone(&adapter),
        registry,
    }));
    let endpoint = MessagingSwitchboard::portfolio_update_account();
    msgbus::register_account_state_endpoint(endpoint, TypedHandler::from(|_: &AccountState| {}));
    let state = AccountState::new(
        AccountId::from("SIM-001"),
        AccountType::Cash,
        vec![AccountBalance::new(
            Money::from("100 USD"),
            Money::from("20 USD"),
            Money::from("80 USD"),
        )],
        vec![],
        true,
        UUID4::new(),
        UnixNanos::from(100),
        UnixNanos::from(101),
        Some(Currency::USD()),
    );
    msgbus::send_account_state(endpoint, &state);
    msgbus::publish_account_state("events.account.SIM-001".into(), &state);

    msgbus::clear_bus_tap();
    drop(adapter);
    let writer = Arc::try_unwrap(writer).expect("sole writer reference");
    writer.close(run_ended_draft()).expect("close writer");
    let backend = backend.lock();
    assert_eq!(
        backend.high_watermark().unwrap(),
        2,
        "one state and RunEnded"
    );
    let entry = backend.scan_seq(1).unwrap().unwrap();
    assert_eq!(entry.payload_type.as_str(), "AccountState");
    let decoded: AccountState = rmp_serde::from_slice(&entry.payload).unwrap();
    assert_eq!(decoded.event_id, state.event_id);
    assert_eq!(decoded.account_id, state.account_id);
    assert_eq!(decoded.balances, state.balances);
}

#[rstest]
fn tap_path_writes_headers_from_command_fields() {
    // End-to-end: a SubmitOrder published with populated correlation_id and
    // causation_id must reach the writer with both headers on the entry. This is the
    // contract that makes correlation-keyed forensics filtering and causation-walk
    // tree reconstruction work once strategies populate the fields at minting time.
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();

    let (writer, backend_arc) = writer_with_open_run("run-tap-headers", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = Arc::new(BusCaptureAdapter::new(
        Arc::clone(&writer),
        Arc::clone(&registry),
        noop_halt(),
    ));
    let tap: Rc<dyn BusTap> = Rc::new(HeadersAwareAdapterTap {
        adapter: Arc::clone(&adapter),
        registry: Arc::clone(&registry),
    });
    msgbus::set_bus_tap(tap);

    let correlation = UUID4::new();
    let caused = UUID4::new();
    let mut cmd = make_submit_order(ClientOrderId::from("O-tap-hdr"));
    cmd.correlation_id = Some(correlation);
    cmd.causation_id = Some(caused);

    msgbus::publish_any(Topic::from("exec.command.SubmitOrder"), &cmd);

    drain(&writer, 1);

    let backend = backend_arc.lock();
    let entry = backend.scan_seq(1).expect("scan").expect("present");
    assert_eq!(entry.headers.correlation_id, Some(correlation));
    assert_eq!(entry.headers.causation_id, Some(caused));

    drop(backend);
    msgbus::clear_bus_tap();
    drop(adapter);
    let writer = Arc::try_unwrap(writer).expect("sole writer reference");
    let _ = writer.close(run_ended_draft()).expect("close writer");
}

#[rstest]
fn tap_path_writes_headers_from_data_response_correlation_handler() {
    #[derive(serde::Deserialize)]
    struct CapturedResponse {
        correlation_id: UUID4,
        completed: bool,
        sub_correlation_id: Option<UUID4>,
        failure_reason: Option<String>,
        payload_type: Option<String>,
        payload: Option<bytes::Bytes>,
    }

    // Data responses dispatch through the bus correlation-response path rather than a
    // publish topic or endpoint. The tap still captures the DataResponse envelope and
    // forwards its correlation_id into event-store headers.
    let bus = MessageBus::new(TraderId::from("TRADER-001"), UUID4::new(), None, None);
    let _bus_rc = bus.register_message_bus();

    let (writer, backend_arc) = writer_with_open_run("run-tap-data-response-headers", noop_halt());
    let registry = Arc::new(default_registry());
    let adapter = Arc::new(BusCaptureAdapter::new(
        Arc::clone(&writer),
        Arc::clone(&registry),
        noop_halt(),
    ));
    let tap: Rc<dyn BusTap> = Rc::new(HeadersAwareAdapterTap {
        adapter: Arc::clone(&adapter),
        registry: Arc::clone(&registry),
    });
    msgbus::set_bus_tap(tap);

    let correlation = UUID4::new();
    let handler_called = Rc::new(RefCell::new(false));
    let handler_called_clone = Rc::clone(&handler_called);
    msgbus::register_response_handler(
        &correlation,
        TypedHandler::from(move |_resp: &DataResponseEnvelope| {
            *handler_called_clone.borrow_mut() = true;
        }),
    );

    let response = QuotesResponse::new(
        correlation,
        ClientId::from("BINANCE"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        Vec::new(),
        None,
        None,
        UnixNanos::from(30),
        None,
    );
    msgbus::send_response(&correlation, &DataResponse::Quotes(response.clone()));

    drain(&writer, 1);

    assert!(*handler_called.borrow());
    let backend = backend_arc.lock();
    let entry = backend.scan_seq(1).expect("scan").expect("present");
    assert_eq!(entry.headers.correlation_id, Some(correlation));
    assert_eq!(entry.headers.causation_id, None);
    assert_eq!(entry.payload_type.as_str(), "DataResponseEnvelope");
    assert_eq!(entry.topic, MessagingSwitchboard::data_response_topic());

    let envelope: CapturedResponse =
        rmp_serde::from_slice(&entry.payload).expect("decode response envelope");
    assert_eq!(envelope.correlation_id, correlation);
    assert!(envelope.completed);
    assert_eq!(envelope.sub_correlation_id, None);
    assert_eq!(envelope.failure_reason, None);
    assert_eq!(envelope.payload_type.as_deref(), Some("QuotesResponse"));
    let decoded: QuotesResponse =
        rmp_serde::from_slice(envelope.payload.as_ref().unwrap()).expect("decode quotes payload");
    assert_eq!(decoded.correlation_id, response.correlation_id);
    assert_eq!(decoded.client_id, response.client_id);
    assert_eq!(decoded.instrument_ids, response.instrument_ids);
    assert!(decoded.data.is_empty());

    drop(backend);
    msgbus::clear_bus_tap();
    drop(adapter);
    let writer = Arc::try_unwrap(writer).expect("sole writer reference");
    let _ = writer.close(run_ended_draft()).expect("close writer");
}
