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

//! Feed handler for parsing Coinbase WebSocket messages into Nautilus types.

use std::{
    collections::VecDeque,
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ahash::{AHashMap, AHashSet};
use futures_util::future::BoxFuture;
use nautilus_core::{
    AtomicMap, UnixNanos,
    string::secret::SecretString,
    time::{AtomicTime, get_atomic_clock_realtime},
};
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_model::{
    data::{Bar, BarType, InstrumentStatus, OrderBookDeltas, QuoteTick, TradeTick},
    identifiers::{AccountId, InstrumentId, Symbol},
    instruments::{Instrument, InstrumentAny},
    reports::OrderStatusReport,
};
use nautilus_network::{RECONNECTED, error::SendError, websocket::WebSocketClient};
use serde::Deserialize;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use crate::{
    common::{consts::COINBASE_VENUE, enums::CoinbaseWsChannel},
    websocket::{
        client::{COINBASE_WS_SUBSCRIPTION_KEYS, MarketDataTopic},
        error::CoinbaseWsError,
        messages::{
            CoinbaseWsMessage, WsEventType, WsL2DataEvent, WsMarketTradesEvent, WsOrderUpdate,
            WsTickerEvent,
        },
        parse::{
            candle_bar_type, parse_ws_candle, parse_ws_l2_snapshot, parse_ws_l2_update,
            parse_ws_status_product, parse_ws_ticker, parse_ws_trade,
            parse_ws_user_event_to_order_status_report,
        },
    },
};

fn instrument_id_from_product(product_id: &Ustr) -> InstrumentId {
    InstrumentId::new(Symbol::new(*product_id), *COINBASE_VENUE)
}

fn resolve_instrument_id_from_aliases(
    aliases: &AHashMap<Ustr, Ustr>,
    product_id: &Ustr,
) -> InstrumentId {
    let resolved = aliases.get(product_id).copied().unwrap_or(*product_id);
    instrument_id_from_product(&resolved)
}

/// Commands sent from [`super::client::CoinbaseWebSocketClient`] to the feed handler.
pub enum HandlerCommand {
    /// Provides the network-level WebSocket client.
    SetClient(WebSocketClient),
    /// Subscribes with a serialized payload that is zeroized on drop.
    Subscribe {
        channel: crate::common::enums::CoinbaseWsChannel,
        product_ids: Vec<Ustr>,
        payload: SecretString,
    },
    /// Unsubscribes with a serialized payload that is zeroized on drop.
    Unsubscribe {
        channel: crate::common::enums::CoinbaseWsChannel,
        product_ids: Vec<Ustr>,
        payload: SecretString,
    },
    /// Writes book subscription payloads in order on one connection, then opens `gate`.
    ///
    /// `completion` receives the write result; cancelling `cancel` abandons the write.
    BookSubscription {
        payloads: Vec<SecretString>,
        cancel: CancellationToken,
        gate: SnapshotGate,
        completion: tokio::sync::oneshot::Sender<Result<(), CoinbaseWsError>>,
    },
    /// Disconnects the WebSocket.
    Disconnect,
    /// Caches instruments for precision lookups during parsing.
    InitializeInstruments(Vec<InstrumentAny>),
    /// Updates a single instrument in the cache.
    UpdateInstrument(Box<InstrumentAny>),
    /// Registers a bar type for candle parsing.
    AddBarType { key: String, bar_type: BarType },
    /// Removes a bar type registration.
    RemoveBarType { key: String },
    /// Sets the account ID used when emitting user-channel execution reports.
    SetAccountId(AccountId),
}

#[derive(Debug)]
pub(super) enum FeedCommand {
    Direct(HandlerCommand),
    Book(BookCommand),
}

impl From<HandlerCommand> for FeedCommand {
    fn from(command: HandlerCommand) -> Self {
        Self::Direct(command)
    }
}

pub(super) struct BookCommand {
    pub(super) product_id: Ustr,
    pub(super) payloads: Vec<SecretString>,
    pub(super) publication: Option<Arc<BookWriteCancellation>>,
    pub(super) cancel: CancellationToken,
    pub(super) gate: SnapshotGate,
    pub(super) completion: tokio::sync::oneshot::Sender<Result<(), CoinbaseWsError>>,
}

impl Debug for BookCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "BookCommand({}, {})",
            self.product_id,
            self.payloads.len()
        )
    }
}

impl Debug for HandlerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SetClient(_) => f.write_str("SetClient"),
            Self::Subscribe { channel, .. } => write!(f, "Subscribe({channel:?})"),
            Self::Unsubscribe { channel, .. } => write!(f, "Unsubscribe({channel:?})"),
            Self::BookSubscription { payloads, .. } => {
                write!(f, "BookSubscription({})", payloads.len())
            }
            Self::Disconnect => f.write_str("Disconnect"),
            Self::InitializeInstruments(v) => write!(f, "InitializeInstruments({})", v.len()),
            Self::UpdateInstrument(i) => write!(f, "UpdateInstrument({})", i.id()),
            Self::AddBarType { key, .. } => write!(f, "AddBarType({key})"),
            Self::RemoveBarType { key } => write!(f, "RemoveBarType({key})"),
            Self::SetAccountId(id) => write!(f, "SetAccountId({id})"),
        }
    }
}

/// Carrier for a single user-channel order update.
///
/// Pairs the parsed [`OrderStatusReport`] with the resolved instrument and raw venue payload.
/// The execution client uses REST fill history for authoritative trade identities and values.
///
/// `is_snapshot` identifies a snapshot of open orders, including snapshots after reconnect.
/// Snapshots restate cumulative quantities rather than fresh executions. The execution client
/// suppresses unfilled snapshot reports without order context.
#[derive(Clone, Debug)]
pub struct UserOrderUpdate {
    pub report: Box<OrderStatusReport>,
    pub update: Box<WsOrderUpdate>,
    pub instrument: InstrumentAny,
    pub is_snapshot: bool,
    pub ts_event: UnixNanos,
    pub ts_init: UnixNanos,
}

/// Nautilus-typed messages produced by the feed handler.
#[derive(Clone, Debug)]
pub enum NautilusWsMessage {
    /// Trade tick from `market_trades` channel.
    Trade(TradeTick),
    /// Quote tick from ticker channel.
    Quote(QuoteTick),
    /// Order book deltas from `l2_data` channel.
    Deltas(OrderBookDeltas),
    /// Bar from candles channel.
    Bar(Bar),
    /// Order status update from the user channel.
    UserOrder(Box<UserOrderUpdate>),
    /// Futures balance summary snapshot from the
    /// `futures_balance_summary` channel.
    FuturesBalanceSummary(Box<crate::websocket::messages::WsFcmBalanceSummary>),
    /// Instrument status update from the `status` channel. Emitted for every
    /// product the venue reports; the data client filters by subscription.
    InstrumentStatus(Box<InstrumentStatus>),
    /// The connection was re-established after a drop.
    Reconnected,
    /// An envelope's `sequence_num` skips, repeats, or goes backward.
    ///
    /// Emitted before the messages of the envelope that revealed the gap.
    SequenceGap { expected: u64, received: u64 },
    /// An error occurred during message processing.
    Error(String),
}

#[derive(Clone, Debug)]
pub(crate) struct BookPublication {
    cancel: Arc<BookWriteCancellation>,
    epoch: u64,
    current_epoch: Arc<AtomicU64>,
    attempt_cancel: Option<CancellationToken>,
}

impl BookPublication {
    pub(crate) fn is_current(&self) -> bool {
        !self.cancel.is_cancelled()
            && self.current_epoch.load(Ordering::Acquire) == self.epoch
            && self
                .attempt_cancel
                .as_ref()
                .is_none_or(|token| !token.is_cancelled())
    }
}

#[derive(Debug, Default)]
pub(super) struct BookWriteCancellation {
    cancelled: AtomicBool,
    signal: CancellationToken,
}

impl BookWriteCancellation {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.signal.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    async fn cancelled(&self) {
        if !self.is_cancelled() {
            self.signal.cancelled().await;
        }
    }
}

#[derive(Debug)]
pub(crate) enum FeedOutput {
    Message(NautilusWsMessage),
    Book {
        deltas: OrderBookDeltas,
        publication: Arc<BookPublication>,
    },
    LostSnapshot {
        instrument_id: InstrumentId,
        publication: BookPublication,
    },
}

impl FeedOutput {
    pub(super) fn into_message(self) -> Option<NautilusWsMessage> {
        match self {
            Self::Message(message) => Some(message),
            Self::Book {
                deltas,
                publication,
            } if publication.is_current() => Some(NautilusWsMessage::Deltas(deltas)),
            Self::Book { .. } | Self::LostSnapshot { .. } => None,
        }
    }
}

#[derive(Deserialize)]
struct SequencedEnvelope {
    sequence_num: u64,
}

#[derive(Deserialize)]
struct VenueError {
    #[serde(rename = "type")]
    kind: String,
    message: String,
}

/// Processes raw WebSocket messages into Nautilus domain types.
#[derive(Debug)]
pub struct FeedHandler {
    clock: &'static AtomicTime,
    signal: Arc<std::sync::atomic::AtomicBool>,
    client: Option<Arc<WebSocketClient>>,
    connection_epoch: u64,
    frame_epoch: u64,
    cmd_rx: FeedCommands,
    raw_rx: FeedFrames,
    frames_received: u64,
    pending_sends: VecDeque<PendingSend>,
    books_written: AHashSet<Ustr>,
    books_confirmed: AHashMap<Ustr, (InstrumentId, Arc<BookPublication>)>,
    instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    /// Shared with [`super::client::CoinbaseWebSocketClient`]; consulted in
    /// `resolve_instrument_id_from_aliases` to re-key inbound messages whose wire
    /// `product_id` is the canonical alias of a subscribed/submitted product.
    subscription_aliases: Arc<AtomicMap<Ustr, Ustr>>,
    market_data_subscriptions: Option<Arc<AtomicMap<MarketDataTopic, Vec<InstrumentId>>>>,
    bar_types: AHashMap<String, BarType>,
    account_id: Option<AccountId>,
    buffer: Vec<NautilusWsMessage>,
    book_output: VecDeque<FeedOutput>,
    last_heartbeat_counter: Option<u64>,
    highest_sequence_num: Option<u64>,
}

impl FeedHandler {
    /// Creates a new [`FeedHandler`] instance.
    pub fn new(
        signal: Arc<std::sync::atomic::AtomicBool>,
        cmd_rx: tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>,
        raw_rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
        subscription_aliases: Arc<AtomicMap<Ustr, Ustr>>,
    ) -> Self {
        Self::with_frames(
            signal,
            FeedCommands::Direct(cmd_rx),
            FeedFrames::Direct(raw_rx),
            subscription_aliases,
        )
    }

    pub(super) fn with_frames(
        signal: Arc<std::sync::atomic::AtomicBool>,
        cmd_rx: FeedCommands,
        raw_rx: FeedFrames,
        subscription_aliases: Arc<AtomicMap<Ustr, Ustr>>,
    ) -> Self {
        Self {
            clock: get_atomic_clock_realtime(),
            signal,
            client: None,
            connection_epoch: 0,
            frame_epoch: 0,
            cmd_rx,
            raw_rx,
            frames_received: 0,
            pending_sends: VecDeque::new(),
            books_written: AHashSet::new(),
            books_confirmed: AHashMap::new(),
            instruments: Arc::new(AtomicMap::new()),
            subscription_aliases,
            market_data_subscriptions: None,
            bar_types: AHashMap::new(),
            account_id: None,
            buffer: Vec::new(),
            book_output: VecDeque::new(),
            last_heartbeat_counter: None,
            highest_sequence_num: None,
        }
    }

    pub(crate) fn with_instruments(
        mut self,
        instruments: Arc<AtomicMap<InstrumentId, InstrumentAny>>,
    ) -> Self {
        self.instruments = instruments;
        self
    }

    pub(super) fn with_market_data_subscriptions(
        mut self,
        subscriptions: Option<Arc<AtomicMap<MarketDataTopic, Vec<InstrumentId>>>>,
    ) -> Self {
        self.market_data_subscriptions = subscriptions;
        self
    }

    /// Sets the account ID used to stamp user-channel execution reports.
    pub fn set_account_id(&mut self, account_id: AccountId) {
        self.account_id = Some(account_id);
    }

    /// Polls for the next output message, processing commands and raw messages.
    ///
    /// Returns `None` when the handler should shut down.
    pub async fn next(&mut self) -> Option<NautilusWsMessage> {
        loop {
            if let Some(message) = self.next_output().await?.into_message() {
                return Some(message);
            }
        }
    }

    pub(super) async fn next_output(&mut self) -> Option<FeedOutput> {
        loop {
            if self.signal.load(Ordering::Acquire) {
                self.buffer.clear();
                self.book_output.clear();
                return None;
            }

            if let Some(msg) = self.buffer.pop() {
                return Some(FeedOutput::Message(msg));
            }

            if let Some(output) = self.book_output.pop_front() {
                return Some(output);
            }

            match self.next_input().await? {
                FeedInput::SendCompleted => {}
                FeedInput::Command(FeedCommand::Direct(cmd)) => {
                    if !self.handle_command(cmd) {
                        return None;
                    }
                }
                FeedInput::Command(FeedCommand::Book(book)) => self.handle_book_command(book),
                FeedInput::Frame(epoch, raw) => {
                    self.frames_received += 1;

                    if let Some(output) = self.handle_frame(epoch, raw).await? {
                        return Some(FeedOutput::Message(output));
                    }
                }
            }
        }
    }

    async fn next_input(&mut self) -> Option<FeedInput> {
        let Some(pending) = self.pending_sends.front_mut() else {
            return receive_input(&mut self.cmd_rx, &mut self.raw_rx).await;
        };

        if let PendingSend::Book(book) = pending {
            match book.progress {
                BookWriteProgress::Queued => book.start(
                    self.frames_received + self.raw_rx.len() as u64,
                    self.market_data_subscriptions
                        .is_some()
                        .then_some(&mut self.books_written),
                ),
                BookWriteProgress::Draining(through) if self.frames_received >= through => {
                    self.finish_book_write(Some(Ok(())));
                    return Some(FeedInput::SendCompleted);
                }
                BookWriteProgress::Draining(_) => {
                    return receive_input(&mut self.cmd_rx, &mut self.raw_rx).await;
                }
                BookWriteProgress::Sending(_) => {}
            }
        }

        tokio::select! {
            biased;
            result = pending.receipt() => {
                self.advance_send(result);
                Some(FeedInput::SendCompleted)
            }
            input = receive_input(&mut self.cmd_rx, &mut self.raw_rx) => input,
        }
    }

    async fn handle_frame(
        &mut self,
        epoch: Option<u64>,
        frame: Message,
    ) -> Option<Option<NautilusWsMessage>> {
        if let Some(epoch) = epoch {
            if epoch < self.frame_epoch {
                return Some(None);
            }

            if epoch > self.frame_epoch {
                self.reset_frame_sequence(epoch);
            }

            if matches!(&frame, Message::Text(text) if text.as_str() == RECONNECTED) {
                return Some(Some(self.handle_reconnected(epoch)));
            }
        }

        match frame {
            Message::Text(text) => Some(self.handle_text(&text)),
            Message::Ping(data) => {
                if let Some(client) = &self.client
                    && let Err(e) = client.send_pong(data.to_vec()).await
                {
                    log::warn!("Failed to send pong: {e}");
                }

                Some(None)
            }
            Message::Close(_) => None,
            _ => Some(None),
        }
    }

    fn handle_command(&mut self, cmd: HandlerCommand) -> bool {
        match cmd {
            HandlerCommand::SetClient(client) => {
                // Tagged ingress starts at the transport's initial epoch and advances on reconnect markers
                if matches!(self.raw_rx, FeedFrames::Direct(_)) {
                    self.connection_epoch = client.connection_epoch();
                    self.frame_epoch = self.connection_epoch;
                }

                self.client = Some(Arc::new(client));
            }
            HandlerCommand::Subscribe {
                channel,
                product_ids,
                payload,
            } => {
                self.queue_subscription(payload, Some((channel, product_ids)));
            }
            HandlerCommand::Unsubscribe { payload, .. } => {
                self.queue_subscription(payload, None);
            }
            HandlerCommand::BookSubscription {
                payloads,
                cancel,
                gate,
                completion,
            } => {
                self.queue_book_subscription(None, payloads, None, cancel, gate, completion);
            }
            HandlerCommand::Disconnect => {
                if let Some(client) = self.client.take() {
                    client.notify_closed();
                }

                return false;
            }
            HandlerCommand::InitializeInstruments(instruments) => {
                for inst in instruments {
                    self.instruments.insert(inst.id(), inst);
                }
            }
            HandlerCommand::UpdateInstrument(inst) => {
                self.instruments.insert(inst.id(), *inst);
            }
            HandlerCommand::AddBarType { key, bar_type } => {
                self.bar_types.insert(key, bar_type);
            }
            HandlerCommand::RemoveBarType { key } => {
                self.bar_types.remove(&key);
            }
            HandlerCommand::SetAccountId(account_id) => {
                self.account_id = Some(account_id);
            }
        }

        true
    }

    fn handle_book_command(&mut self, book: BookCommand) {
        if book.publication.is_none() {
            self.books_confirmed.remove(&book.product_id);
        }

        self.queue_book_subscription(
            Some(book.product_id),
            book.payloads,
            book.publication,
            book.cancel,
            book.gate,
            book.completion,
        );
    }

    fn queue_subscription(
        &mut self,
        payload: SecretString,
        subscribe: Option<(CoinbaseWsChannel, Vec<Ustr>)>,
    ) {
        let Some(client) = self.client.clone() else {
            log::warn!("Cannot send subscription, no WebSocket client set");
            return;
        };

        let subscriptions = self.market_data_subscriptions.clone();

        self.pending_sends
            .push_back(PendingSend::Subscription(Box::pin(async move {
                if let Some((channel, products)) = subscribe
                    && matches!(
                        channel,
                        CoinbaseWsChannel::Ticker
                            | CoinbaseWsChannel::MarketTrades
                            | CoinbaseWsChannel::Candles
                    )
                    && let Some(subscriptions) = subscriptions
                {
                    let subscriptions = subscriptions.load();

                    if products
                        .iter()
                        .any(|&product_id| !subscriptions.contains_key(&(channel, product_id)))
                    {
                        return;
                    }
                }

                if let Err(e) = client
                    .send_text(
                        payload.expose_secret().to_owned(),
                        Some(COINBASE_WS_SUBSCRIPTION_KEYS.as_slice()),
                    )
                    .await
                {
                    log::error!("Failed to send subscription: {e}");
                }
            })));
    }

    fn queue_book_subscription(
        &mut self,
        product_id: Option<Ustr>,
        payloads: Vec<SecretString>,
        publication: Option<Arc<BookWriteCancellation>>,
        cancel: CancellationToken,
        gate: SnapshotGate,
        completion: tokio::sync::oneshot::Sender<Result<(), CoinbaseWsError>>,
    ) {
        let Some(client) = self.client.clone() else {
            let _ = completion.send(Err(CoinbaseWsError::ChannelSend(
                "no WebSocket client set".to_string(),
            )));
            return;
        };

        if payloads.is_empty() {
            self.pending_sends
                .push_back(PendingSend::Subscription(Box::pin(async move {
                    if !cancel.is_cancelled() {
                        gate.open();
                        let _ = completion.send(Ok(()));
                    }
                })));

            return;
        }

        self.pending_sends
            .push_back(PendingSend::Book(Box::new(PendingBookWrite {
                product_id,
                client,
                epoch: product_id.map(|_| self.connection_epoch),
                replace: payloads.len() > 1,
                payloads: payloads.into_iter(),
                publication,
                cancel,
                gate,
                completion,
                progress: BookWriteProgress::Queued,
                snapshot: None,
            })));
    }

    fn advance_send(&mut self, result: BookWriteResult) {
        let Some(PendingSend::Book(book)) = self.pending_sends.front_mut() else {
            self.pending_sends.pop_front();
            return;
        };

        if matches!(result, Some(Ok(()))) {
            if !book.payloads.as_slice().is_empty() {
                book.progress = BookWriteProgress::Queued;
                return;
            }

            let queued_frames = self.raw_rx.len();
            if book.snapshot.is_some() && queued_frames > 0 {
                // Frames queued before the receipt still belong to this write's snapshot gate
                book.progress =
                    BookWriteProgress::Draining(self.frames_received + queued_frames as u64);
                return;
            }
        }

        self.finish_book_write(result);
    }

    fn finish_book_write(&mut self, result: BookWriteResult) {
        let Some(PendingSend::Book(book)) = self.pending_sends.pop_front() else {
            return;
        };

        let product_id = book.product_id;

        if let Some((snapshot, publication)) = book.finish(result)
            && let Some(product_id) = product_id
            && let Some(requested) = self.subscription_aliases.get_cloned(&product_id)
        {
            let instrument_id = instrument_id_from_product(&requested);
            let publication = Arc::new(publication);
            if let Some(snapshot) = snapshot {
                snapshot.release(instrument_id, &publication, &mut self.book_output);
            }

            self.books_confirmed
                .insert(product_id, (instrument_id, publication));
        }
    }

    fn handle_text(&mut self, text: &str) -> Option<NautilusWsMessage> {
        if text == RECONNECTED {
            let epoch = self
                .client
                .as_ref()
                .map_or(self.connection_epoch, |client| client.connection_epoch());
            self.reset_frame_sequence(epoch);
            return Some(self.handle_reconnected(epoch));
        }

        let ts_init = self.clock.get_time_ns();

        let msg: CoinbaseWsMessage = match serde_json::from_str(text) {
            Ok(m) => m,
            Err(e) => {
                self.invalidate_book_prefix();

                // Coinbase rejects requests (e.g. over the rate limit) with an error frame that
                // has no channel or product
                if let Ok(error) = serde_json::from_str::<VenueError>(text)
                    && error.kind == "error"
                {
                    return Some(NautilusWsMessage::Error(error.message));
                }

                log::warn!("Failed to parse WS message: {e}");

                // An envelope this handler cannot parse can still advance the connection sequence
                let envelope = serde_json::from_str::<SequencedEnvelope>(text).ok()?;
                return self.note_sequence_num(envelope.sequence_num).map(
                    |(expected, received)| NautilusWsMessage::SequenceGap { expected, received },
                );
            }
        };

        let sequence_num = msg.sequence_num();
        let obsolete = self
            .highest_sequence_num
            .is_some_and(|highest| sequence_num <= highest);
        let gap = self.note_sequence_num(sequence_num);

        let output = match msg {
            CoinbaseWsMessage::L2Data { .. } if self.frame_epoch != self.connection_epoch => None,
            CoinbaseWsMessage::L2Data { events, .. } if obsolete => {
                self.record_obsolete_book_snapshots(&events);
                None
            }
            _ => self.dispatch_message(msg, ts_init),
        };

        match gap {
            Some((expected, received)) => {
                // The buffer pops from its end, so this keeps the envelope's messages after the gap
                if let Some(output) = output {
                    self.buffer.push(output);
                }
                Some(NautilusWsMessage::SequenceGap { expected, received })
            }
            None => output,
        }
    }

    fn handle_reconnected(&mut self, epoch: u64) -> NautilusWsMessage {
        if epoch != self.connection_epoch {
            self.connection_epoch = epoch;
            self.books_written.clear();
            self.books_confirmed.clear();
        }

        self.invalidate_book_prefix();
        NautilusWsMessage::Reconnected
    }

    fn reset_frame_sequence(&mut self, epoch: u64) {
        self.frame_epoch = epoch;
        self.last_heartbeat_counter = None;
        self.highest_sequence_num = None;
    }

    fn dispatch_message(
        &mut self,
        msg: CoinbaseWsMessage,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        match msg {
            CoinbaseWsMessage::L2Data {
                timestamp, events, ..
            } => self.handle_l2_events(&events, &timestamp, ts_init),
            CoinbaseWsMessage::MarketTrades { events, .. } => {
                self.handle_market_trades(&events, ts_init)
            }
            CoinbaseWsMessage::Ticker {
                timestamp, events, ..
            } => self.handle_ticker(CoinbaseWsChannel::Ticker, &events, &timestamp, ts_init),
            CoinbaseWsMessage::TickerBatch {
                timestamp, events, ..
            } => self.handle_ticker(CoinbaseWsChannel::TickerBatch, &events, &timestamp, ts_init),
            CoinbaseWsMessage::Candles { events, .. } => self.handle_candles(&events, ts_init),
            CoinbaseWsMessage::Heartbeats { events, .. } => {
                for event in events {
                    if let Some((expected, actual)) =
                        self.note_heartbeat_counter(event.heartbeat_counter)
                    {
                        log::warn!("Heartbeat counter gap: expected {expected}, was {actual}");
                    }
                }
                None
            }
            CoinbaseWsMessage::Subscriptions { events, .. } => {
                // Coinbase emits this after every subscribe and unsubscribe
                // with the full current subscription set, so it's noisy at
                // INFO and not strictly a "confirmation" of the latest action.
                log::debug!("Subscription state: {events:?}");
                None
            }
            CoinbaseWsMessage::User {
                timestamp, events, ..
            } => self.handle_user_events(&events, &timestamp, ts_init),
            CoinbaseWsMessage::FuturesBalanceSummary { events, .. } => {
                self.handle_futures_balance_summary(events)
            }
            CoinbaseWsMessage::Status {
                timestamp, events, ..
            } => self.handle_status_events(&events, &timestamp, ts_init),
        }
    }

    fn note_sequence_num(&mut self, sequence_num: u64) -> Option<(u64, u64)> {
        let highest = self.highest_sequence_num;
        self.highest_sequence_num = Some(highest.unwrap_or_default().max(sequence_num));

        if self.frame_epoch != self.connection_epoch {
            return None;
        }

        let gap = highest.and_then(|highest| {
            let expected = highest.saturating_add(1);
            (sequence_num != expected || sequence_num == highest)
                .then_some((expected, sequence_num))
        });

        match gap {
            Some((expected, received)) if received > expected => self.note_book_gap(),
            Some(_) => self.invalidate_book_prefix(),
            None => {}
        }

        gap
    }

    fn note_heartbeat_counter(&mut self, counter: u64) -> Option<(u64, u64)> {
        let gap = self.last_heartbeat_counter.and_then(|last| {
            let expected = last.saturating_add(1);
            (counter != expected).then_some((expected, counter))
        });
        self.last_heartbeat_counter = Some(counter);
        gap
    }

    fn handle_l2_events(
        &mut self,
        events: &[WsL2DataEvent],
        timestamp: &str,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let ts_event = match crate::http::parse::parse_rfc3339_timestamp(timestamp) {
            Ok(ts) => ts,
            Err(e) => {
                log::warn!("Failed to parse L2 message timestamp {timestamp}: {e}");
                ts_init
            }
        };

        let mut first: Option<NautilusWsMessage> = None;
        let aliases = self
            .market_data_subscriptions
            .is_none()
            .then(|| self.subscription_aliases.load());
        let aliases = aliases.as_ref().map(|aliases| aliases.as_ref());
        for event in events {
            if let Some(msg) = self.handle_l2_event(event, aliases, ts_event, ts_init) {
                if first.is_none() {
                    first = Some(msg);
                } else {
                    self.buffer.push(msg);
                }
            }
        }

        if first.is_some() {
            self.buffer.reverse();
        }
        first
    }

    fn handle_l2_event(
        &mut self,
        event: &WsL2DataEvent,
        direct_aliases: Option<&AHashMap<Ustr, Ustr>>,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let product_id = event.product_id;
        let pending = direct_aliases.is_none() && self.pending_book_snapshot(product_id).is_some();

        let (instrument_id, publication) = if let Some(aliases) = direct_aliases {
            (
                resolve_instrument_id_from_aliases(aliases, &product_id),
                None,
            )
        } else if pending {
            let requested = self.subscription_aliases.get_cloned(&product_id)?;
            (instrument_id_from_product(&requested), None)
        } else {
            let (instrument_id, publication) = self.books_confirmed.get(&product_id)?;
            if !publication.is_current() {
                return None;
            }

            (*instrument_id, Some(Arc::clone(publication)))
        };

        let instruments = self.instruments.load();

        let Some(instrument) = instruments.get(&instrument_id) else {
            log::warn!("No instrument cached for {instrument_id}");
            return None;
        };

        let result = match event.event_type {
            WsEventType::Snapshot => parse_ws_l2_snapshot(event, instrument, ts_event, ts_init),
            WsEventType::Update => parse_ws_l2_update(event, instrument, ts_event, ts_init),
        }
        .inspect_err(|e| log::warn!("Failed to parse L2 event: {e}"));

        let frames_received = self.frames_received;
        if pending && let Some(prefix) = self.pending_book_snapshot(product_id) {
            prefix.record(frames_received, event.event_type, result.ok());
            return None;
        }

        let deltas = result.ok()?;

        if let Some(publication) = publication {
            self.book_output.push_back(FeedOutput::Book {
                deltas,
                publication,
            });

            return None;
        }

        Some(NautilusWsMessage::Deltas(deltas))
    }

    fn pending_book_snapshot(&mut self, product_id: Ustr) -> Option<&mut PendingBookSnapshot> {
        let Some(PendingSend::Book(book)) = self.pending_sends.front_mut() else {
            return None;
        };

        if book.product_id != Some(product_id) {
            return None;
        }

        book.snapshot.as_mut()
    }

    fn invalidate_book_prefix(&mut self) {
        if let Some(PendingSend::Book(book)) = self.pending_sends.front_mut()
            && let Some(snapshot) = book.snapshot.as_mut()
        {
            snapshot.invalidate();
        }
    }

    fn note_book_gap(&mut self) {
        let frame = self.frames_received;

        if let Some(PendingSend::Book(book)) = self.pending_sends.front_mut()
            && let Some(snapshot) = book.snapshot.as_mut()
            && frame > snapshot.frames_before_write
        {
            snapshot.note_gap();
        }
    }

    fn record_obsolete_book_snapshots(&mut self, events: &[WsL2DataEvent]) {
        let frames_received = self.frames_received;

        for event in events
            .iter()
            .filter(|event| event.event_type == WsEventType::Snapshot)
        {
            if let Some(prefix) = self.pending_book_snapshot(event.product_id) {
                prefix.record(frames_received, event.event_type, None);
            }
        }
    }

    fn handle_market_trades(
        &mut self,
        events: &[WsMarketTradesEvent],
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let channel = CoinbaseWsChannel::MarketTrades;
        let subscriptions = self
            .market_data_subscriptions
            .as_ref()
            .map(|subs| subs.load());
        let aliases = self.subscription_aliases.load();
        let instruments = self.instruments.load();
        let mut first = None;

        for trade in events.iter().flat_map(|event| &event.trades) {
            for instrument_id in market_data_destinations(
                subscriptions.as_deref().map(Arc::as_ref),
                &aliases,
                (channel, trade.product_id),
            ) {
                let Some(instrument) = instruments.get(&instrument_id) else {
                    log::warn!("No instrument cached for {instrument_id}");
                    continue;
                };

                match parse_ws_trade(trade, instrument, ts_init).map(NautilusWsMessage::Trade) {
                    Ok(msg) if first.is_none() => first = Some(msg),
                    Ok(msg) => self.buffer.push(msg),
                    Err(e) => log::warn!("Failed to parse trade: {e}"),
                }
            }
        }

        self.buffer.reverse();
        first
    }

    fn handle_ticker(
        &mut self,
        channel: CoinbaseWsChannel,
        events: &[WsTickerEvent],
        timestamp: &str,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let ts_event = crate::http::parse::parse_rfc3339_timestamp(timestamp).unwrap_or(ts_init);
        let subscriptions = self
            .market_data_subscriptions
            .as_ref()
            .filter(|_| channel == CoinbaseWsChannel::Ticker)
            .map(|subs| subs.load());
        let aliases = self.subscription_aliases.load();
        let instruments = self.instruments.load();
        let mut first = None;

        for ticker in events.iter().flat_map(|event| &event.tickers) {
            for instrument_id in market_data_destinations(
                subscriptions.as_deref().map(Arc::as_ref),
                &aliases,
                (channel, ticker.product_id),
            ) {
                let Some(instrument) = instruments.get(&instrument_id) else {
                    log::warn!("No instrument cached for {instrument_id}");
                    continue;
                };

                match parse_ws_ticker(ticker, instrument, ts_event, ts_init)
                    .map(NautilusWsMessage::Quote)
                {
                    Ok(msg) if first.is_none() => first = Some(msg),
                    Ok(msg) => self.buffer.push(msg),
                    Err(e) => log::warn!("Failed to parse ticker: {e}"),
                }
            }
        }

        self.buffer.reverse();
        first
    }

    fn handle_user_events(
        &mut self,
        events: &[crate::websocket::messages::WsUserEvent],
        timestamp: &str,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let Some(account_id) = self.account_id else {
            log::debug!(
                "Dropping user event: account_id not set (call SetAccountId after connect)"
            );
            return None;
        };

        let ts_event = match crate::http::parse::parse_rfc3339_timestamp(timestamp) {
            Ok(ts) => ts,
            Err(e) => {
                log::warn!("Failed to parse user message timestamp {timestamp}: {e}");
                ts_init
            }
        };

        let mut first: Option<NautilusWsMessage> = None;
        let aliases = self.subscription_aliases.load();

        for event in events {
            let is_snapshot = matches!(event.event_type, WsEventType::Snapshot);

            for order in &event.orders {
                let instrument_id = resolve_instrument_id_from_aliases(&aliases, &order.product_id);
                let instrument = match self.instruments.get_cloned(&instrument_id) {
                    Some(inst) => inst,
                    None => {
                        log::warn!("No instrument cached for {instrument_id}");
                        continue;
                    }
                };

                self.emit_user_event_messages(
                    order,
                    &instrument,
                    account_id,
                    is_snapshot,
                    ts_event,
                    ts_init,
                    &mut first,
                );
            }
        }

        if first.is_some() {
            self.buffer.reverse();
        }
        first
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_user_event_messages(
        &mut self,
        order: &WsOrderUpdate,
        instrument: &InstrumentAny,
        account_id: AccountId,
        is_snapshot: bool,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
        first: &mut Option<NautilusWsMessage>,
    ) {
        let report = match parse_ws_user_event_to_order_status_report(
            order, instrument, account_id, ts_event, ts_init,
        ) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("Failed to parse user order update: {e}");
                return;
            }
        };

        let msg = NautilusWsMessage::UserOrder(Box::new(UserOrderUpdate {
            report: Box::new(report),
            update: Box::new(order.clone()),
            instrument: instrument.clone(),
            is_snapshot,
            ts_event,
            ts_init,
        }));

        if first.is_none() {
            *first = Some(msg);
        } else {
            self.buffer.push(msg);
        }
    }

    fn handle_status_events(
        &mut self,
        events: &[crate::websocket::messages::WsStatusEvent],
        timestamp: &str,
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let ts_event = crate::http::parse::parse_rfc3339_timestamp(timestamp).unwrap_or(ts_init);

        let mut first: Option<NautilusWsMessage> = None;

        for event in events {
            for product in &event.products {
                let instrument_id = instrument_id_from_product(&product.id);

                let Some(status) =
                    parse_ws_status_product(product, instrument_id, ts_event, ts_init)
                else {
                    continue;
                };
                let msg = NautilusWsMessage::InstrumentStatus(Box::new(status));

                if first.is_none() {
                    first = Some(msg);
                } else {
                    self.buffer.push(msg);
                }
            }
        }

        if first.is_some() {
            self.buffer.reverse();
        }
        first
    }

    fn handle_futures_balance_summary(
        &mut self,
        events: Vec<crate::websocket::messages::WsFuturesBalanceSummaryEvent>,
    ) -> Option<NautilusWsMessage> {
        let mut first: Option<NautilusWsMessage> = None;

        for event in events {
            let msg = NautilusWsMessage::FuturesBalanceSummary(Box::new(event.fcm_balance_summary));

            if first.is_none() {
                first = Some(msg);
            } else {
                self.buffer.push(msg);
            }
        }

        if first.is_some() {
            self.buffer.reverse();
        }
        first
    }

    fn handle_candles(
        &mut self,
        events: &[crate::websocket::messages::WsCandlesEvent],
        ts_init: UnixNanos,
    ) -> Option<NautilusWsMessage> {
        let subscriptions = self
            .market_data_subscriptions
            .as_ref()
            .map(|subs| subs.load());
        let subscriptions = subscriptions.as_deref().map(Arc::as_ref);
        let aliases = self.subscription_aliases.load();
        let instruments = self.instruments.load();
        let mut first = None;

        for candle in events.iter().flat_map(|event| &event.candles) {
            let direct_bar_type = if subscriptions.is_some() {
                None
            } else {
                let key = candle.product_id.as_str();

                let Some(&bar_type) = self.bar_types.get(key) else {
                    log::debug!("No bar type registered for {key}");
                    continue;
                };

                Some(bar_type)
            };

            for instrument_id in market_data_destinations(
                subscriptions,
                &aliases,
                (CoinbaseWsChannel::Candles, candle.product_id),
            ) {
                let Some(instrument) = instruments.get(&instrument_id) else {
                    log::warn!("No instrument cached for {instrument_id}");
                    continue;
                };

                let bar_type = direct_bar_type.unwrap_or_else(|| candle_bar_type(instrument_id));
                match parse_ws_candle(candle, bar_type, instrument, ts_init)
                    .map(NautilusWsMessage::Bar)
                {
                    Ok(msg) if first.is_none() => first = Some(msg),
                    Ok(msg) => self.buffer.push(msg),
                    Err(e) => log::warn!("Failed to parse candle: {e}"),
                }
            }
        }

        self.buffer.reverse();
        first
    }
}

enum FeedInput {
    Command(FeedCommand),
    Frame(Option<u64>, Message),
    SendCompleted,
}

#[derive(Debug)]
pub(super) enum FeedCommands {
    Direct(tokio::sync::mpsc::UnboundedReceiver<HandlerCommand>),
    Client(tokio::sync::mpsc::UnboundedReceiver<FeedCommand>),
}

impl FeedCommands {
    async fn recv(&mut self) -> Option<FeedCommand> {
        match self {
            Self::Direct(commands) => commands.recv().await.map(FeedCommand::Direct),
            Self::Client(commands) => commands.recv().await,
        }
    }
}

#[derive(Debug)]
pub(super) enum FeedFrames {
    Direct(tokio::sync::mpsc::UnboundedReceiver<Message>),
    Connection(tokio::sync::mpsc::UnboundedReceiver<(u64, Message)>),
}

impl FeedFrames {
    fn len(&self) -> usize {
        match self {
            Self::Direct(frames) => frames.len(),
            Self::Connection(frames) => frames.len(),
        }
    }

    async fn recv(&mut self) -> Option<(Option<u64>, Message)> {
        match self {
            Self::Direct(frames) => Some((None, frames.recv().await?)),
            Self::Connection(frames) => {
                let (epoch, frame) = frames.recv().await?;
                Some((Some(epoch), frame))
            }
        }
    }
}

async fn receive_input(cmd_rx: &mut FeedCommands, raw_rx: &mut FeedFrames) -> Option<FeedInput> {
    tokio::select! {
        Some(cmd) = cmd_rx.recv() => Some(FeedInput::Command(cmd)),
        Some((epoch, frame)) = raw_rx.recv() => Some(FeedInput::Frame(epoch, frame)),
        else => None,
    }
}

type BookWriteResult = Option<Result<(), CoinbaseWsError>>;

enum PendingSend {
    Subscription(BoxFuture<'static, ()>),
    Book(Box<PendingBookWrite>),
}

impl Debug for PendingSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PendingSend")
    }
}

impl PendingSend {
    async fn receipt(&mut self) -> BookWriteResult {
        if let Self::Book(book) = self
            && let BookWriteProgress::Sending(send) = &mut book.progress
        {
            return send.await;
        }

        if let Self::Subscription(send) = self {
            send.await;
        }

        None
    }
}

enum BookWriteProgress {
    Queued,
    Sending(BoxFuture<'static, BookWriteResult>),
    Draining(u64),
}

struct PendingBookWrite {
    product_id: Option<Ustr>,
    client: Arc<WebSocketClient>,
    epoch: Option<u64>,
    replace: bool,
    payloads: std::vec::IntoIter<SecretString>,
    publication: Option<Arc<BookWriteCancellation>>,
    cancel: CancellationToken,
    gate: SnapshotGate,
    completion: tokio::sync::oneshot::Sender<Result<(), CoinbaseWsError>>,
    progress: BookWriteProgress,
    snapshot: Option<PendingBookSnapshot>,
}

impl PendingBookWrite {
    fn start(&mut self, frames_before_write: u64, books_written: Option<&mut AHashSet<Ustr>>) {
        let epoch = *self
            .epoch
            .get_or_insert_with(|| self.client.connection_epoch());
        let payload = self
            .payloads
            .next()
            .expect("queued write must have a payload");

        if let Some(publication) = &self.publication
            && !publication.is_cancelled()
            && self.payloads.as_slice().is_empty()
            && let Some(books_written) = books_written
            && let Some(product_id) = self.product_id
            && !self.cancel.is_cancelled()
            && self.client.connection_epoch() == epoch
        {
            self.snapshot = Some(PendingBookSnapshot {
                frames_before_write,
                // Coinbase's subscription response does not identify the generation of a snapshot
                fresh_product: books_written.len() < BOOK_WRITE_HISTORY_MAX
                    && books_written.insert(product_id),
                attempt_cancel: self.replace.then(|| self.cancel.clone()),
                state: SnapshotPrefix::Waiting,
            });
        }

        let client = self.client.clone();
        let cancel = self.cancel.clone();
        let publication = self.publication.clone();
        self.progress = BookWriteProgress::Sending(Box::pin(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                () = publication_cancelled(publication.as_deref()) => {
                    Some(Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged)))
                }
                result = write_book_payload(&client, &payload, epoch) => Some(result),
            }
        }));
    }

    fn finish(
        self,
        result: BookWriteResult,
    ) -> Option<(Option<PendingBookSnapshot>, BookPublication)> {
        if self.cancel.is_cancelled() {
            return None;
        }

        let mut result = result?;
        if result.is_ok()
            && (Some(self.client.connection_epoch()) != self.epoch
                || self
                    .publication
                    .as_deref()
                    .is_some_and(BookWriteCancellation::is_cancelled))
        {
            result = Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged));
        }

        let written = result.is_ok();
        if written {
            self.gate.open();
        }

        if let Err(Err(e)) = self.completion.send(result) {
            log::debug!("Book subscription write did not complete: {e}");
        }

        if !written {
            return None;
        }

        let publication = BookPublication {
            cancel: self.publication?,
            epoch: self.epoch?,
            current_epoch: self.client.connection_epoch_atomic(),
            attempt_cancel: None,
        };

        publication
            .is_current()
            .then_some((self.snapshot, publication))
    }
}

async fn publication_cancelled(publication: Option<&BookWriteCancellation>) {
    match publication {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn write_book_payload(
    client: &WebSocketClient,
    payload: &SecretString,
    epoch: u64,
) -> Result<(), CoinbaseWsError> {
    if client.connection_epoch() != epoch {
        return Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged));
    }

    client
        .send_text_on_connection(
            payload.expose_secret().to_owned(),
            Some(COINBASE_WS_SUBSCRIPTION_KEYS.as_slice()),
            epoch,
        )
        .await
        .map_err(CoinbaseWsError::TransportSend)
}

const BOOK_WRITE_HISTORY_MAX: usize = 4_096;
const BOOK_PREFIX_EVENTS_MAX: usize = 64;
const BOOK_PREFIX_DELTAS_MAX: usize = 65_536;

enum SnapshotPrefix {
    Waiting,
    WaitingAfterGap,
    Buffered {
        events: Vec<OrderBookDeltas>,
        deltas_count: usize,
    },
    Lost,
}

struct PendingBookSnapshot {
    frames_before_write: u64,
    fresh_product: bool,
    attempt_cancel: Option<CancellationToken>,
    state: SnapshotPrefix,
}

impl PendingBookSnapshot {
    fn record(
        &mut self,
        frames_received: u64,
        event_type: WsEventType,
        deltas: Option<OrderBookDeltas>,
    ) {
        if frames_received <= self.frames_before_write {
            return;
        }

        match (&mut self.state, event_type, deltas) {
            (
                SnapshotPrefix::Waiting | SnapshotPrefix::WaitingAfterGap,
                WsEventType::Snapshot,
                Some(deltas),
            ) if self.fresh_product && deltas.deltas.len() <= BOOK_PREFIX_DELTAS_MAX => {
                self.state = SnapshotPrefix::Buffered {
                    deltas_count: deltas.deltas.len(),
                    events: vec![deltas],
                };
            }
            (SnapshotPrefix::Waiting | SnapshotPrefix::WaitingAfterGap, WsEventType::Update, _)
            | (SnapshotPrefix::Lost, _, _) => {}
            (
                SnapshotPrefix::Buffered {
                    events,
                    deltas_count,
                },
                WsEventType::Update,
                Some(deltas),
            ) if events.len() < BOOK_PREFIX_EVENTS_MAX
                && *deltas_count + deltas.deltas.len() <= BOOK_PREFIX_DELTAS_MAX =>
            {
                *deltas_count += deltas.deltas.len();
                events.push(deltas);
            }
            _ => self.state = SnapshotPrefix::Lost,
        }
    }

    fn invalidate(&mut self) {
        if matches!(self.state, SnapshotPrefix::Buffered { .. }) {
            self.state = SnapshotPrefix::Lost;
        }
    }

    fn note_gap(&mut self) {
        if matches!(self.state, SnapshotPrefix::Waiting) {
            self.state = SnapshotPrefix::WaitingAfterGap;
        } else {
            self.invalidate();
        }
    }

    fn release(
        self,
        instrument_id: InstrumentId,
        publication: &Arc<BookPublication>,
        output: &mut VecDeque<FeedOutput>,
    ) {
        match self.state {
            SnapshotPrefix::Waiting => {}
            SnapshotPrefix::Buffered { events, .. } => {
                output.extend(events.into_iter().map(|deltas| FeedOutput::Book {
                    deltas,
                    publication: publication.clone(),
                }));
            }
            SnapshotPrefix::WaitingAfterGap | SnapshotPrefix::Lost => {
                output.push_back(FeedOutput::LostSnapshot {
                    instrument_id,
                    publication: BookPublication {
                        attempt_cancel: self.attempt_cancel,
                        ..publication.as_ref().clone()
                    },
                });
            }
        }
    }
}

fn market_data_destinations<'a>(
    subscriptions: Option<&'a AHashMap<MarketDataTopic, Vec<InstrumentId>>>,
    aliases: &AHashMap<Ustr, Ustr>,
    topic: MarketDataTopic,
) -> impl Iterator<Item = InstrumentId> + use<'a> {
    let (subscribed, direct) = match subscriptions {
        Some(subscriptions) => (
            subscriptions.get(&topic).map_or(&[][..], Vec::as_slice),
            None,
        ),
        None => (
            &[][..],
            Some(resolve_instrument_id_from_aliases(aliases, &topic.1)),
        ),
    };

    subscribed.iter().copied().chain(direct)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        num::NonZeroU32,
        sync::{Arc, atomic::AtomicBool},
        time::Duration,
    };

    use futures_util::StreamExt;
    use nautilus_model::{
        enums::BookAction,
        identifiers::Symbol,
        instruments::CurrencyPair,
        types::{Currency, Price, Quantity},
    };
    use nautilus_network::{
        ratelimiter::quota::Quota,
        websocket::{WebSocketConfig, channel_message_handler},
    };
    use rstest::rstest;

    use super::*;
    use crate::common::{consts::COINBASE_VENUE, testing::load_test_fixture};

    pub(crate) fn book_publication(current: bool) -> BookPublication {
        let cancel = Arc::new(BookWriteCancellation::default());
        if !current {
            cancel.cancel();
        }

        BookPublication {
            cancel,
            epoch: 0,
            current_epoch: Arc::new(AtomicU64::new(0)),
            attempt_cancel: None,
        }
    }

    fn test_handler() -> FeedHandler {
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicMap::new()),
        )
    }

    fn btc_usd_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("BTC-USD"), *COINBASE_VENUE);
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("BTC-USD"))
                .base_currency(Currency::get_or_create_crypto("BTC"))
                .quote_currency(Currency::get_or_create_crypto("USD"))
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00000001"))
                .min_quantity(Quantity::from("0.00000001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    #[tokio::test]
    async fn pending_book_write_keeps_other_books_and_retirement_moving() {
        let (client, _network_rx, mut wire_rx, server) = capture_book_writes(1, None).await;
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicMap::new()),
        );

        let instrument = btc_usd_instrument();
        let instrument_id = instrument.id();
        handler.instruments.insert(instrument_id, instrument);
        handler.handle_command(HandlerCommand::SetClient(client));

        let cancel = CancellationToken::new();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (completion, mut response) = tokio::sync::oneshot::channel();
        handler.queue_book_subscription(
            None,
            vec![SecretString::from("unused")],
            None,
            cancel.clone(),
            gate.clone(),
            completion,
        );

        let Some(PendingSend::Book(book)) = handler.pending_sends.front_mut() else {
            panic!("Expected the pending book write");
        };

        let write_cancel = cancel.clone();
        book.progress = BookWriteProgress::Sending(Box::pin(async move {
            write_cancel.cancelled().await;
            None
        }));

        let payload = r#"{"type":"unsubscribe","channel":"level2","product_ids":["ETH-USD"]}"#;
        let (completion, unsubscribe) = tokio::sync::oneshot::channel();
        cmd_tx
            .send(HandlerCommand::BookSubscription {
                payloads: vec![SecretString::from(payload)],
                cancel: CancellationToken::new(),
                gate: SnapshotGate::default(),
                completion,
            })
            .unwrap();

        assert!(futures_util::poll!(Box::pin(handler.next())).is_pending());
        assert_eq!(handler.pending_sends.len(), 2);

        raw_tx
            .send(Message::Text(
                load_test_fixture("ws_l2_data_snapshot.json").into(),
            ))
            .unwrap();
        let message = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap()
            .unwrap();

        let NautilusWsMessage::Deltas(deltas) = message else {
            panic!("Expected the BTC-USD snapshot, received {message:?}");
        };

        assert_eq!(deltas.instrument_id, instrument_id);
        assert_eq!(deltas.deltas[0].action, BookAction::Clear);
        assert!(gate.lock().is_closed());
        assert_eq!(
            response.try_recv().unwrap_err(),
            tokio::sync::oneshot::error::TryRecvError::Empty
        );
        assert_eq!(
            wire_rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        cancel.cancel();

        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = async { tokio::join!(wire_rx.recv(), unsubscribe) } => result,
                item = handler.next() => panic!("Unexpected feed output: {item:?}"),
            }
        })
        .await
        .unwrap();

        assert_eq!(observed.0.unwrap(), (0, payload.to_owned()));
        observed.1.unwrap().unwrap();
        assert_eq!(
            response.try_recv().unwrap_err(),
            tokio::sync::oneshot::error::TryRecvError::Closed
        );
        assert!(gate.lock().is_closed());

        cmd_tx.send(HandlerCommand::Disconnect).unwrap();
        assert!(handler.next().await.is_none());
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn empty_direct_book_write_completes_without_sending() {
        let (client, raw_rx, mut wire, server) = capture_book_writes(1, None).await;
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicMap::new()),
        );

        handler.handle_command(HandlerCommand::SetClient(client));
        let (completion, receipt) = tokio::sync::oneshot::channel();
        let gate = SnapshotGate::default();
        gate.lock().close();
        commands
            .send(HandlerCommand::BookSubscription {
                payloads: Vec::new(),
                cancel: CancellationToken::new(),
                gate: gate.clone(),
                completion,
            })
            .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                received = receipt => received.unwrap().unwrap(),
                output = handler.next_output() => panic!("Unexpected feed output: {output:?}"),
            }
        })
        .await
        .unwrap();

        assert!(!gate.lock().is_closed());
        assert_eq!(
            wire.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn direct_book_write_uses_the_active_socket_before_reconnect_notification() {
        let (client, mut network, mut wire, server) = capture_book_writes(2, None).await;
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicMap::new()),
        );

        handler.handle_command(HandlerCommand::SetClient(client));
        let client = handler.client.as_ref().unwrap();
        let epoch = client.connection_epoch();
        assert!(client.request_reconnect());
        let marker = tokio::time::timeout(Duration::from_secs(5), network.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(client.connection_epoch(), epoch + 1);

        let (completion, receipt) = tokio::sync::oneshot::channel();
        let gate = SnapshotGate::default();
        gate.lock().close();
        commands
            .send(HandlerCommand::BookSubscription {
                payloads: vec![
                    SecretString::from("unsubscribe"),
                    SecretString::from("subscribe"),
                ],
                cancel: CancellationToken::new(),
                gate: gate.clone(),
                completion,
            })
            .unwrap();

        let (unsubscribe, subscribe) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = async {
                    receipt.await.unwrap().unwrap();
                    (wire.recv().await.unwrap(), wire.recv().await.unwrap())
                } => result,
                message = handler.next() => panic!("Unexpected feed output: {message:?}"),
            }
        })
        .await
        .unwrap();

        assert_eq!(unsubscribe, (1, "unsubscribe".to_owned()));
        assert_eq!(subscribe, (1, "subscribe".to_owned()));
        assert!(!gate.lock().is_closed());
        raw.send(marker).unwrap();
        let reconnected = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reconnected, NautilusWsMessage::Reconnected));

        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn first_book_write_releases_only_its_snapshot_and_updates_after_receipt() {
        let (mut handler, raw, server) = managed_book_feed().await;
        let mut stale = book_frame("ws_l2_data_snapshot.json", 0);
        stale["events"][0]["updates"][0]["new_quantity"] = serde_json::json!("9.00000000");
        send_frame(&raw, &stale);
        let write = stall_book_subscribe(&mut handler, false);

        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 1));
        send_frame(&raw, &book_frame("ws_ticker.json", 2));
        let quote = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            quote,
            FeedOutput::Message(NautilusWsMessage::Quote(_))
        ));
        assert!(write.gate.lock().is_closed());
        assert!(futures_util::poll!(Box::pin(handler.next_output())).is_pending());

        // The receipt can become ready while the update is still in the raw channel
        send_frame(&raw, &book_frame("ws_l2_data_update.json", 3));
        write.receipt.send(Some(Ok(()))).unwrap();
        let mut outputs = Vec::new();

        for index in 0..2 {
            let output = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
                .await
                .unwrap()
                .unwrap();

            let FeedOutput::Book {
                deltas,
                publication,
            } = output
            else {
                panic!("Expected a guarded book event, received {output:?}");
            };

            assert!(publication.is_current());
            assert_eq!(deltas.instrument_id, InstrumentId::from("BTC-USD.COINBASE"));
            outputs.push(deltas);

            if index == 0 {
                let mut later = book_frame("ws_l2_data_update.json", 4);
                later["events"][0]["updates"][0]["new_quantity"] = serde_json::json!("3.00000000");
                send_frame(&raw, &later);
            }
        }

        let [snapshot, update] = outputs.as_slice() else {
            panic!("Expected a snapshot followed by an update");
        };

        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        assert_eq!(snapshot.deltas[1].order.size, Quantity::from("1.50000000"));
        assert_eq!(update.deltas[0].action, BookAction::Update);
        assert_eq!(update.deltas[0].order.size, Quantity::from("2.00000000"));
        assert!(!write.gate.lock().is_closed());
        write.response.await.unwrap().unwrap();

        let current = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(
            matches!(current, Some(FeedOutput::Book { deltas, publication })
            if publication.is_current() && deltas.deltas[0].order.size == Quantity::from("3.00000000"))
        );

        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn queued_book_write_cannot_publish_frames_from_the_retired_book() {
        let (client, _network_rx, mut wire, server) = capture_book_writes(1, None).await;
        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = managed_book_handler(client, FeedFrames::Direct(raw_rx));
        let old = stall_book_subscribe(&mut handler, false);
        old.receipt.send(Some(Ok(()))).unwrap();
        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 0));
        let queued = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap()
            .unwrap();
        old.response.await.unwrap().unwrap();

        let FeedOutput::Book { publication, .. } = queued else {
            panic!("Expected a guarded snapshot, received {queued:?}");
        };

        assert!(publication.is_current());
        old.publication.cancel();

        let (receipt, ready) = tokio::sync::oneshot::channel();
        let (completion, _) = tokio::sync::oneshot::channel();
        handler.queue_book_subscription(
            None,
            vec![SecretString::from("other book")],
            None,
            CancellationToken::new(),
            SnapshotGate::default(),
            completion,
        );

        let Some(PendingSend::Book(other)) = handler.pending_sends.front_mut() else {
            panic!("Expected the other book's pending write");
        };

        other.start(handler.frames_received, None);
        other.progress = BookWriteProgress::Sending(Box::pin(async { ready.await.unwrap() }));

        let (completion, response) = tokio::sync::oneshot::channel();
        let gate = SnapshotGate::default();
        gate.lock().close();
        handler.handle_book_command(BookCommand {
            product_id: Ustr::from("BTC-USD"),
            payloads: vec![SecretString::from("new book")],
            publication: Some(Arc::default()),
            cancel: CancellationToken::new(),
            gate: gate.clone(),
            completion,
        });

        let mut stale = book_frame("ws_l2_data_snapshot.json", 1);
        stale["events"][0]["updates"][0]["new_quantity"] = serde_json::json!("9.00000000");
        send_frame(&raw, &stale);
        send_frame(&raw, &book_frame("ws_ticker.json", 2));
        let barrier = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(matches!(
            barrier,
            Some(FeedOutput::Message(NautilusWsMessage::Quote(_)))
        ));
        assert!(!publication.is_current());
        assert!(gate.lock().is_closed());

        receipt.send(Some(Ok(()))).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                output = handler.next_output() => panic!("Unexpected book output: {output:?}"),
                result = response => result.unwrap().unwrap(),
            }
        })
        .await
        .unwrap();

        let sent = tokio::time::timeout(Duration::from_secs(5), wire.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sent, (0, "new book".to_owned()));
        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 3));
        let fresh = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(
            matches!(fresh, Some(FeedOutput::Book { deltas, publication })
            if publication.is_current() && deltas.deltas[1].order.size == Quantity::from("1.50000000"))
        );
        assert!(!gate.lock().is_closed());

        finish_test_feed(handler, server).await;
    }

    #[rstest]
    #[case::initial(false)]
    #[case::replacement(true)]
    #[tokio::test]
    async fn superseded_book_write_cannot_consume_the_replay_snapshot(#[case] replace: bool) {
        let (client, mut network_raw, mut wire, server) = capture_book_writes(2, None).await;
        let old_epoch = client.connection_epoch();
        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = managed_book_handler(client, FeedFrames::Connection(raw_rx));
        let client = handler.client.as_ref().unwrap().clone();
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        handler.cmd_rx = FeedCommands::Client(cmd_rx);

        let (completion, obsolete_receipt) = tokio::sync::oneshot::channel();
        let obsolete = Arc::new(BookWriteCancellation::default());
        let gate = SnapshotGate::default();
        gate.lock().close();

        let payloads = if replace {
            vec![
                SecretString::from("obsolete unsubscribe"),
                SecretString::from("obsolete subscribe"),
            ]
        } else {
            vec![SecretString::from("obsolete subscribe")]
        };

        let product_id = Ustr::from("BTC-USD");
        commands
            .send(FeedCommand::Book(BookCommand {
                product_id,
                payloads,
                publication: Some(obsolete.clone()),
                cancel: CancellationToken::new(),
                gate: gate.clone(),
                completion,
            }))
            .unwrap();

        assert!(client.request_reconnect());
        let marker = tokio::time::timeout(Duration::from_secs(5), network_raw.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(marker.to_text().unwrap(), RECONNECTED);
        let epoch = client.connection_epoch();
        assert_eq!(epoch, old_epoch + 1);

        // Force the reconnect frame to win while the old command is still unread
        assert!(matches!(
            handler.handle_frame(Some(epoch), marker).await,
            Some(Some(NautilusWsMessage::Reconnected))
        ));
        obsolete.cancel();
        let (completion, replay_receipt) = tokio::sync::oneshot::channel();
        commands
            .send(FeedCommand::Book(BookCommand {
                product_id,
                payloads: vec![SecretString::from("replay subscribe")],
                publication: Some(Arc::default()),
                cancel: CancellationToken::new(),
                gate: gate.clone(),
                completion,
            }))
            .unwrap();

        let sent = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                observed = wire.recv() => observed.unwrap(),
                output = handler.next_output() => panic!("Unexpected feed output: {output:?}"),
            }
        })
        .await
        .unwrap();

        assert_eq!(sent, (1, "replay subscribe".to_owned()));
        assert!(matches!(
            obsolete_receipt.await.unwrap(),
            Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged))
        ));

        let fresh = book_frame("ws_l2_data_snapshot.json", 0);
        raw.send((epoch, Message::Text(fresh.to_string().into())))
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(
            matches!(output, Some(FeedOutput::Book { deltas, publication })
            if publication.is_current() && deltas.deltas[1].order.size == Quantity::from("1.50000000"))
        );
        replay_receipt.await.unwrap().unwrap();
        assert!(!gate.lock().is_closed());
        assert_eq!(
            wire.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn startup_book_write_stays_on_initial_epoch_until_reconnect_marker() {
        let (client, mut network_raw, mut wire, server) = capture_book_writes(2, None).await;
        let initial_epoch = client.connection_epoch();
        assert!(client.request_reconnect());
        let marker = tokio::time::timeout(Duration::from_secs(5), network_raw.recv())
            .await
            .unwrap()
            .unwrap();
        let epoch = client.connection_epoch();
        assert_eq!(epoch, initial_epoch + 1);

        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = managed_book_handler(client, FeedFrames::Connection(raw_rx));
        let product_id = Ustr::from("BTC-USD");
        let (completion, startup_receipt) = tokio::sync::oneshot::channel();
        let gate = SnapshotGate::default();
        gate.lock().close();
        handler.handle_book_command(BookCommand {
            product_id,
            payloads: vec![SecretString::from("startup subscribe")],
            publication: Some(Arc::default()),
            cancel: CancellationToken::new(),
            gate: gate.clone(),
            completion,
        });

        let unsent = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                receipt = startup_receipt => receipt.unwrap(),
                output = handler.next_output() => panic!("Unexpected feed output: {output:?}"),
            }
        })
        .await
        .unwrap();

        assert!(matches!(
            unsent,
            Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged))
        ));
        assert!(gate.lock().is_closed());
        assert_eq!(
            wire.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        raw.send((epoch, marker)).unwrap();
        let reconnect = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(matches!(
            reconnect,
            Some(FeedOutput::Message(NautilusWsMessage::Reconnected))
        ));
        let (completion, replay_receipt) = tokio::sync::oneshot::channel();
        handler.handle_book_command(BookCommand {
            product_id,
            payloads: vec![SecretString::from("replay subscribe")],
            publication: Some(Arc::default()),
            cancel: CancellationToken::new(),
            gate: gate.clone(),
            completion,
        });

        let sent = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                observed = wire.recv() => observed.unwrap(),
                output = handler.next_output() => panic!("Unexpected feed output: {output:?}"),
            }
        })
        .await
        .unwrap();

        assert_eq!(sent, (1, "replay subscribe".to_owned()));
        let image = book_frame("ws_l2_data_snapshot.json", 0);
        raw.send((epoch, Message::Text(image.to_string().into())))
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(
            matches!(received, Some(FeedOutput::Book { deltas, publication })
            if publication.is_current() && deltas.deltas[1].order.size == Quantity::from("1.50000000"))
        );
        replay_receipt.await.unwrap().unwrap();
        assert!(!gate.lock().is_closed());
        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn immediate_replacement_snapshot_retries_before_publishing_a_current_image() {
        use nautilus_common::live::dst::time::Instant;

        use crate::book::sync::BookSyncTracker;

        let (client, _network_rx, mut wire, server) = capture_book_writes(1, None).await;
        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = managed_book_handler(client, FeedFrames::Direct(raw_rx));
        let product_id = Ustr::from("BTC-USD");
        let id = InstrumentId::from("BTC-USD.COINBASE");
        let tracker = BookSyncTracker::default();
        tracker.record_subscription(id, Instant::now(), SnapshotGate::default());
        assert!(tracker.record_snapshot(id, Instant::now()));
        assert_eq!(tracker.mark_connection_gap(), [id]);
        let recovery = tracker.claim_recovery(id).unwrap();
        handler.books_written.insert(product_id);

        let (attempts, mut attempt_rx) = tokio::sync::mpsc::unbounded_channel();

        let recovering = recovery.run(
            id,
            Duration::ZERO,
            |cancel, gate| {
                let (completion, written) = tokio::sync::oneshot::channel();
                attempts.send((cancel, gate, completion)).unwrap();
                async move { written.await.unwrap() }
            },
            |_| true,
            CoinbaseWsError::ChannelSend,
            || CoinbaseWsError::Timeout("Unexpected deadline for disabled wait".to_string()),
        );

        let unsub = r#"{"type":"unsubscribe","channel":"level2","product_ids":["BTC-USD"]}"#;
        let sub = r#"{"type":"subscribe","channel":"level2","product_ids":["BTC-USD"]}"#;

        let responding = async {
            let mut publication: Option<Arc<BookWriteCancellation>> = None;

            for attempt in 0..2 {
                let (cancel, gate, completion) = attempt_rx.recv().await.unwrap();

                if let Some(old) = publication.replace(Arc::default()) {
                    old.cancel();
                    tokio::time::resume();
                }

                handler.handle_book_command(BookCommand {
                    product_id,
                    payloads: vec![SecretString::from(unsub), SecretString::from(sub)],
                    publication: publication.clone(),
                    cancel,
                    gate: gate.clone(),
                    completion,
                });

                let unsubscribe = send_pending_book_payload(&mut handler).await;
                handler.advance_send(unsubscribe);
                let subscribe = send_pending_book_payload(&mut handler).await;
                assert!(matches!(subscribe, Some(Ok(()))));
                assert_eq!(wire.recv().await.unwrap(), (0, unsub.to_owned()));
                assert_eq!(wire.recv().await.unwrap(), (0, sub.to_owned()));

                if attempt == 0 {
                    // Hold the receipt after the real write while the managed feed sees the old image
                    let (receipt, ready) = tokio::sync::oneshot::channel();

                    let Some(PendingSend::Book(book)) = handler.pending_sends.front_mut() else {
                        panic!("Expected the replacement subscribe write");
                    };

                    book.progress =
                        BookWriteProgress::Sending(Box::pin(async { ready.await.unwrap() }));
                    send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 0));
                    send_frame(&raw, &book_frame("ws_ticker.json", 1));
                    assert!(matches!(
                        handler.next_output().await,
                        Some(FeedOutput::Message(NautilusWsMessage::Quote(_)))
                    ));
                    assert!(gate.lock().is_closed());
                    receipt.send(subscribe).unwrap();
                    let lost = handler.next_output().await.unwrap();

                    let FeedOutput::LostSnapshot {
                        instrument_id,
                        publication,
                    } = lost
                    else {
                        panic!("Expected a book-local snapshot loss, received {lost:?}");
                    };

                    assert_eq!(instrument_id, id);
                    tokio::time::pause();
                    assert!(
                        tracker
                            .claim_lost_snapshot_recovery(id, || publication.is_current())
                            .is_none()
                    );
                } else {
                    handler.advance_send(subscribe);
                    assert!(!gate.lock().is_closed());
                    let mut fresh = book_frame("ws_l2_data_snapshot.json", 2);
                    fresh["events"][0]["updates"][0]["new_quantity"] =
                        serde_json::json!("3.00000000");
                    send_frame(&raw, &fresh);
                    let image = handler.next_output().await.unwrap();

                    let FeedOutput::Book {
                        deltas,
                        publication,
                    } = image
                    else {
                        panic!("Expected the confirmed replacement snapshot, received {image:?}");
                    };

                    assert_eq!(deltas.instrument_id, id);
                    assert_eq!(deltas.deltas[1].order.size, Quantity::from("3.00000000"));
                    assert!(
                        tracker.record_snapshot_if(id, Instant::now(), || publication.is_current())
                    );
                }
            }
        };

        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(recovering, responding);
        })
        .await
        .unwrap();

        assert!(recovery.is_accepted());
        assert_eq!(
            wire.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert_eq!(
            attempt_rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        finish_test_feed(handler, server).await;
    }

    async fn send_pending_book_payload(handler: &mut FeedHandler) -> BookWriteResult {
        let Some(pending) = handler.pending_sends.front_mut() else {
            panic!("Expected a pending book write");
        };

        let PendingSend::Book(book) = pending else {
            panic!("Expected a pending book write");
        };

        book.start(handler.frames_received, Some(&mut handler.books_written));
        pending.receipt().await
    }

    #[tokio::test]
    async fn late_old_connection_snapshot_cannot_seed_the_new_book_write() {
        let (client, mut network_raw, _wire, server) = capture_book_writes(2, None).await;
        let old_epoch = client.connection_epoch();
        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = managed_book_handler(client, FeedFrames::Connection(raw_rx));
        let client = handler.client.as_ref().unwrap().clone();

        assert!(client.request_reconnect());
        let marker = tokio::time::timeout(Duration::from_secs(5), network_raw.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(marker.to_text().unwrap(), RECONNECTED);
        let epoch = client.connection_epoch();
        assert_eq!(epoch, old_epoch + 1);
        raw.send((epoch, marker)).unwrap();
        let reconnect = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(matches!(
            reconnect,
            Some(FeedOutput::Message(NautilusWsMessage::Reconnected))
        ));

        let write = stall_book_subscribe(&mut handler, false);
        let mut stale = book_frame("ws_l2_data_snapshot.json", 0);
        stale["events"][0]["updates"][0]["new_quantity"] = serde_json::json!("9.00000000");
        raw.send((old_epoch, Message::Text(stale.to_string().into())))
            .unwrap();
        let fresh = book_frame("ws_l2_data_snapshot.json", 0);
        raw.send((epoch, Message::Text(fresh.to_string().into())))
            .unwrap();
        write.receipt.send(Some(Ok(()))).unwrap();

        let output = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap()
            .unwrap();

        let FeedOutput::Book {
            deltas,
            publication,
        } = output
        else {
            panic!("Expected only the new epoch's snapshot, received {output:?}");
        };

        assert_eq!(deltas.deltas[1].order.size, Quantity::from("1.50000000"));
        assert!(publication.is_current());
        write.response.await.unwrap().unwrap();
        assert!(futures_util::poll!(Box::pin(handler.next_output())).is_pending());

        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn replacement_socket_keeps_unrelated_frames_before_reconnect_marker() {
        let (client, mut network, _wire, server) = capture_book_writes(2, None).await;
        let initial_epoch = client.connection_epoch();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler = managed_book_handler(client, FeedFrames::Connection(rx));
        let product = Ustr::from("BTC-USD");
        let id = instrument_id_from_product(&product);
        handler
            .market_data_subscriptions
            .as_ref()
            .unwrap()
            .insert((CoinbaseWsChannel::MarketTrades, product), vec![id]);
        let client = handler.client.as_ref().unwrap().clone();

        let send = |epoch, fixture, sequence| {
            let frame = book_frame(fixture, sequence);
            tx.send((epoch, Message::Text(frame.to_string().into())))
                .unwrap();
        };

        send(initial_epoch, "ws_ticker.json", 100);
        let old = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap();
        assert!(matches!(old, Some(NautilusWsMessage::Quote(quote)) if quote.instrument_id == id));

        assert!(client.request_reconnect());
        let marker = tokio::time::timeout(Duration::from_secs(5), network.recv())
            .await
            .unwrap()
            .unwrap();
        let epoch = client.connection_epoch();
        assert_eq!(epoch, initial_epoch + 1);
        send(epoch, "ws_ticker.json", 0);
        send(initial_epoch, "ws_ticker.json", 101);
        send(epoch, "ws_market_trades.json", 1);
        tx.send((epoch, marker)).unwrap();
        send(epoch, "ws_ticker.json", 3);

        let frames = tokio::time::timeout(Duration::from_secs(5), async {
            let mut frames = Vec::new();
            for _ in 0..6 {
                frames.push(handler.next().await.unwrap());
            }

            frames
        })
        .await
        .unwrap();

        let timeline: Vec<_> = frames
            .iter()
            .map(|frame| match frame {
                NautilusWsMessage::Quote(quote) if quote.instrument_id == id => "quote",
                NautilusWsMessage::Trade(trade)
                    if trade.instrument_id == id && trade.trade_id.as_str() == "995098700" =>
                {
                    "trade one"
                }
                NautilusWsMessage::Trade(trade)
                    if trade.instrument_id == id && trade.trade_id.as_str() == "995098701" =>
                {
                    "trade two"
                }
                NautilusWsMessage::Reconnected => "reconnected",
                NautilusWsMessage::SequenceGap {
                    expected: 2,
                    received: 3,
                } => "gap",
                _ => panic!("Unexpected frame: {frame:?}"),
            })
            .collect();

        assert_eq!(
            timeline,
            [
                "quote",
                "trade one",
                "trade two",
                "reconnected",
                "gap",
                "quote"
            ]
        );

        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn usable_snapshot_after_gap_can_still_complete_pending_book_write() {
        let (mut handler, raw, server) = managed_book_feed().await;
        let write = stall_book_subscribe(&mut handler, false);
        send_frame(&raw, &book_frame("ws_subscriptions.json", 0));
        send_frame(&raw, &book_frame("ws_heartbeats.json", 2));
        let gap = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(matches!(
            gap,
            Some(FeedOutput::Message(NautilusWsMessage::SequenceGap {
                expected: 1,
                received: 2
            }))
        ));
        assert!(write.gate.lock().is_closed());

        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 3));
        write.receipt.send(Some(Ok(()))).unwrap();
        let image = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(
            matches!(image, Some(FeedOutput::Book { deltas, publication })
            if publication.is_current() && deltas.deltas[0].action == BookAction::Clear)
        );
        write.response.await.unwrap().unwrap();
        assert!(!write.gate.lock().is_closed());
        assert!(futures_util::poll!(Box::pin(handler.next_output())).is_pending());

        finish_test_feed(handler, server).await;
    }

    #[tokio::test]
    async fn unrelated_repeated_update_does_not_invalidate_a_waiting_book() {
        let (mut handler, raw, server) = managed_book_feed().await;
        let write = stall_book_subscribe(&mut handler, false);
        send_frame(&raw, &book_frame("ws_subscriptions.json", 0));
        let mut update = book_frame("ws_l2_data_update.json", 0);
        update["events"][0]["product_id"] = serde_json::json!("ETH-USD");
        send_frame(&raw, &update);

        let gap = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(matches!(
            gap,
            Some(FeedOutput::Message(NautilusWsMessage::SequenceGap {
                expected: 1,
                received: 0
            }))
        ));
        assert!(write.gate.lock().is_closed());

        write.receipt.send(Some(Ok(()))).unwrap();
        assert!(futures_util::poll!(Box::pin(handler.next_output())).is_pending());
        write.response.await.unwrap().unwrap();
        assert!(!write.gate.lock().is_closed());

        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 1));
        let image = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap();
        assert!(
            matches!(image, Some(FeedOutput::Book { deltas, publication })
            if publication.is_current()
                && deltas.instrument_id == btc_usd_instrument().id()
                && deltas.deltas[0].action == BookAction::Clear)
        );

        finish_test_feed(handler, server).await;
    }

    #[derive(PartialEq, Eq)]
    enum EarlySnapshotFailure {
        Ambiguous,
        Gap,
        HistoryFull,
        Missing,
        Obsolete,
        Overflow,
        Replacement,
    }

    #[rstest]
    #[case::ambiguous(EarlySnapshotFailure::Ambiguous)]
    #[case::gap(EarlySnapshotFailure::Gap)]
    #[case::history_full(EarlySnapshotFailure::HistoryFull)]
    #[case::missing(EarlySnapshotFailure::Missing)]
    #[case::obsolete(EarlySnapshotFailure::Obsolete)]
    #[case::overflow(EarlySnapshotFailure::Overflow)]
    #[case::replacement(EarlySnapshotFailure::Replacement)]
    #[tokio::test]
    async fn unsafe_early_snapshot_reports_only_its_book(#[case] failure: EarlySnapshotFailure) {
        let (mut handler, raw, server) = managed_book_feed().await;

        match failure {
            EarlySnapshotFailure::Ambiguous | EarlySnapshotFailure::Replacement => {
                handler.books_written.insert(Ustr::from("BTC-USD"));
            }
            EarlySnapshotFailure::HistoryFull => {
                for index in 0..BOOK_WRITE_HISTORY_MAX {
                    handler
                        .books_written
                        .insert(Ustr::from(&format!("TEST-{index}")));
                }
            }
            EarlySnapshotFailure::Gap
            | EarlySnapshotFailure::Missing
            | EarlySnapshotFailure::Obsolete
            | EarlySnapshotFailure::Overflow => {}
        }

        let replaces = failure == EarlySnapshotFailure::Replacement;
        let write = stall_book_subscribe(&mut handler, replaces);

        let mut subscription_state = book_frame("ws_subscriptions.json", 0);
        subscription_state["events"][0]["subscriptions"] =
            serde_json::json!({"ticker": ["BTC-USD"]});
        send_frame(&raw, &subscription_state);

        let snapshot_sequence = u64::from(failure != EarlySnapshotFailure::Obsolete);

        if failure != EarlySnapshotFailure::Missing {
            send_frame(
                &raw,
                &book_frame("ws_l2_data_snapshot.json", snapshot_sequence),
            );
        }

        let next_sequence = match failure {
            EarlySnapshotFailure::Ambiguous
            | EarlySnapshotFailure::HistoryFull
            | EarlySnapshotFailure::Replacement => 2,
            EarlySnapshotFailure::Gap => {
                send_frame(&raw, &book_frame("ws_l2_data_update.json", 3));
                4
            }
            EarlySnapshotFailure::Missing => {
                send_frame(&raw, &book_frame("ws_heartbeats.json", 2));
                3
            }
            EarlySnapshotFailure::Obsolete => 1,
            EarlySnapshotFailure::Overflow => {
                for sequence in 2..BOOK_PREFIX_EVENTS_MAX as u64 + 2 {
                    send_frame(&raw, &book_frame("ws_l2_data_update.json", sequence));
                }

                BOOK_PREFIX_EVENTS_MAX as u64 + 2
            }
        };

        // All frames are already queued, and the receipt wins the first select
        write.receipt.send(Some(Ok(()))).unwrap();

        let expected_gap = match failure {
            EarlySnapshotFailure::Gap => Some((2, 3)),
            EarlySnapshotFailure::Missing => Some((1, 2)),
            EarlySnapshotFailure::Obsolete => Some((1, 0)),
            _ => None,
        };

        if let Some((expected_gap, received_gap)) = expected_gap {
            let gap = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
                .await
                .unwrap();
            assert!(matches!(
                gap,
                Some(FeedOutput::Message(NautilusWsMessage::SequenceGap { expected, received }))
                    if expected == expected_gap && received == received_gap
            ));
            assert!(write.gate.lock().is_closed());
        }

        let lost = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap()
            .unwrap();

        let FeedOutput::LostSnapshot {
            instrument_id,
            publication,
        } = lost
        else {
            panic!("Expected a book-local snapshot loss, received {lost:?}");
        };

        assert_eq!(instrument_id, InstrumentId::from("BTC-USD.COINBASE"));
        assert!(publication.is_current());
        assert!(!write.gate.lock().is_closed());
        write.response.await.unwrap().unwrap();
        write.cancel.cancel();
        assert_eq!(publication.is_current(), !replaces);

        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", next_sequence));
        let ordinary = tokio::time::timeout(Duration::from_secs(5), handler.next_output())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ordinary, FeedOutput::Book { deltas, publication }
            if publication.is_current() && deltas.deltas[0].action == BookAction::Clear));

        finish_test_feed(handler, server).await;
    }

    #[rstest]
    #[case::write_failed(false, false)]
    #[case::cancelled(true, true)]
    #[case::owner_retired(false, true)]
    #[tokio::test]
    async fn pending_book_prefix_expires_with_its_write_or_owner(
        #[case] cancel: bool,
        #[case] write_succeeds: bool,
    ) {
        let (mut handler, raw, server) = managed_book_feed().await;
        let mut write = stall_book_subscribe(&mut handler, false);
        send_frame(&raw, &book_frame("ws_l2_data_snapshot.json", 0));
        assert!(futures_util::poll!(Box::pin(handler.next_output())).is_pending());

        if cancel {
            write.cancel.cancel();
        } else if write_succeeds {
            write.publication.cancel();
        }

        let result = if write_succeeds {
            Ok(())
        } else {
            Err(CoinbaseWsError::TransportSend(SendError::WriteTimeout))
        };

        write.receipt.send(Some(result)).unwrap();

        assert!(futures_util::poll!(Box::pin(handler.next_output())).is_pending());
        assert!(write.gate.lock().is_closed());

        match (cancel, write_succeeds) {
            (true, _) => assert_eq!(
                write.response.try_recv().unwrap_err(),
                tokio::sync::oneshot::error::TryRecvError::Closed
            ),
            (false, false) => assert!(matches!(
                write.response.try_recv().unwrap(),
                Err(CoinbaseWsError::TransportSend(SendError::WriteTimeout))
            )),
            (false, true) => assert!(matches!(
                write.response.try_recv().unwrap(),
                Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged))
            )),
        }

        finish_test_feed(handler, server).await;
    }

    async fn managed_book_feed() -> (
        FeedHandler,
        tokio::sync::mpsc::UnboundedSender<Message>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client, _network_rx, _wire, server) = capture_book_writes(1, None).await;
        let (raw, raw_rx) = tokio::sync::mpsc::unbounded_channel();

        (
            managed_book_handler(client, FeedFrames::Direct(raw_rx)),
            raw,
            server,
        )
    }

    fn managed_book_handler(client: WebSocketClient, raw_rx: FeedFrames) -> FeedHandler {
        let (_commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let product = Ustr::from("BTC-USD");
        let aliases = Arc::new(AtomicMap::new());
        aliases.insert(product, product);
        let instrument = btc_usd_instrument();
        let subscriptions = Arc::new(AtomicMap::new());
        subscriptions.insert((CoinbaseWsChannel::Ticker, product), vec![instrument.id()]);
        let mut handler = FeedHandler::with_frames(
            Arc::new(AtomicBool::new(false)),
            FeedCommands::Client(cmd_rx),
            raw_rx,
            aliases,
        )
        .with_market_data_subscriptions(Some(subscriptions));
        handler.instruments.insert(instrument.id(), instrument);
        handler.handle_command(HandlerCommand::SetClient(client));
        handler
    }

    struct StalledBookWrite {
        receipt: tokio::sync::oneshot::Sender<BookWriteResult>,
        response: crate::websocket::client::BookWriteResponse,
        cancel: CancellationToken,
        publication: Arc<BookWriteCancellation>,
        gate: SnapshotGate,
    }

    fn stall_book_subscribe(handler: &mut FeedHandler, replace: bool) -> StalledBookWrite {
        let (receipt, ready) = tokio::sync::oneshot::channel();
        let (completion, response) = tokio::sync::oneshot::channel();
        let publication = Arc::new(BookWriteCancellation::default());
        let cancel = CancellationToken::new();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let mut payloads = Vec::new();
        if replace {
            payloads.push(SecretString::from("unsubscribe"));
        }

        payloads.push(SecretString::from("subscribe"));

        handler.queue_book_subscription(
            Some(Ustr::from("BTC-USD")),
            payloads,
            Some(publication.clone()),
            cancel.clone(),
            gate.clone(),
            completion,
        );

        if replace {
            let Some(PendingSend::Book(book)) = handler.pending_sends.front_mut() else {
                panic!("Expected a pending book write");
            };

            book.start(handler.frames_received, Some(&mut handler.books_written));
            handler.advance_send(Some(Ok(())));
        }

        let Some(PendingSend::Book(book)) = handler.pending_sends.front_mut() else {
            panic!("Expected a pending book write");
        };

        book.start(
            handler.frames_received + handler.raw_rx.len() as u64,
            Some(&mut handler.books_written),
        );
        book.progress = BookWriteProgress::Sending(Box::pin(async { ready.await.unwrap() }));

        StalledBookWrite {
            receipt,
            response,
            cancel,
            publication,
            gate,
        }
    }

    fn book_frame(fixture: &str, sequence: u64) -> serde_json::Value {
        let mut frame: serde_json::Value =
            serde_json::from_str(&load_test_fixture(fixture)).unwrap();
        frame["sequence_num"] = serde_json::json!(sequence);
        frame
    }

    fn send_frame(raw: &tokio::sync::mpsc::UnboundedSender<Message>, frame: &serde_json::Value) {
        raw.send(Message::Text(frame.to_string().into())).unwrap();
    }

    async fn finish_test_feed(handler: FeedHandler, server: tokio::task::JoinHandle<()>) {
        handler.client.unwrap().disconnect().await;
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn book_replacement_does_not_split_across_connections() {
        let (client, raw_rx, mut wire_rx, server) =
            capture_book_writes(2, Some(Quota::per_minute(NonZeroU32::MIN))).await;
        let epoch = client.connection_epoch();
        let unsubscribe = r#"{"type":"unsubscribe","channel":"level2","product_ids":["BTC-USD"]}"#;
        let subscribe = r#"{"type":"subscribe","channel":"level2","product_ids":["BTC-USD"]}"#;
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();

        let mut handler = FeedHandler::new(
            Arc::new(AtomicBool::new(false)),
            cmd_rx,
            raw_rx,
            Arc::new(AtomicMap::new()),
        );

        handler.handle_command(HandlerCommand::SetClient(client));
        let client = handler.client.as_ref().unwrap().clone();
        let (completion, receipt) = tokio::sync::oneshot::channel();
        handler.queue_book_subscription(
            Some(Ustr::from("BTC-USD")),
            vec![
                SecretString::from(unsubscribe),
                SecretString::from(subscribe),
            ],
            Some(Arc::default()),
            CancellationToken::new(),
            SnapshotGate::default(),
            completion,
        );

        let first = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                frame = wire_rx.recv() => frame.unwrap(),
                frame = handler.next() => panic!("Unexpected feed output: {frame:?}"),
            }
        })
        .await
        .unwrap();

        assert_eq!(first, (0, unsubscribe.to_owned()));

        assert!(client.request_reconnect());
        let reconnected = tokio::time::timeout(Duration::from_secs(5), handler.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reconnected, NautilusWsMessage::Reconnected));
        assert_eq!(client.connection_epoch(), epoch + 1);

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60)).await;

        let result = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = receipt => result.unwrap(),
                frame = handler.next() => panic!("Unexpected feed output: {frame:?}"),
            }
        })
        .await;

        tokio::time::resume();
        assert!(matches!(
            result.unwrap(),
            Err(CoinbaseWsError::TransportSend(SendError::ConnectionChanged)),
        ));

        client
            .send_text_on_connection("barrier".to_owned(), None, epoch + 1)
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_secs(5), wire_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next, (1, "barrier".to_owned()));
        drop(commands);
        client.disconnect().await;
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    async fn capture_book_writes(
        connections: usize,
        quota: Option<Quota>,
    ) -> (
        WebSocketClient,
        tokio::sync::mpsc::UnboundedReceiver<Message>,
        tokio::sync::mpsc::UnboundedReceiver<(usize, String)>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = WebSocketConfig::builder()
            .url(format!("ws://{}", listener.local_addr().unwrap()))
            .build()
            .unwrap();
        let (wire_tx, wire_rx) = tokio::sync::mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let mut peers = tokio::task::JoinSet::new();

            for connection in 0..connections {
                let (tcp, _) = listener.accept().await.unwrap();
                let tx = wire_tx.clone();

                peers.spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    while let Some(Ok(message)) = socket.next().await {
                        if let Message::Text(payload) = message {
                            tx.send((connection, payload.to_string())).unwrap();
                        }
                    }
                });
            }

            while let Some(outcome) = peers.join_next().await {
                outcome.unwrap();
            }
        });

        let (network_handler, network_rx) = channel_message_handler();
        let client = WebSocketClient::builder()
            .config(config)
            .message_handler(network_handler)
            .keyed_quotas(
                quota
                    .into_iter()
                    .map(|quota| (COINBASE_WS_SUBSCRIPTION_KEYS[0].to_string(), quota))
                    .collect(),
            )
            .connect()
            .await
            .unwrap();
        (client, network_rx, wire_rx, server)
    }

    #[rstest]
    fn unowned_managed_book_does_not_fall_back_to_canonical() {
        let mut handler =
            test_handler().with_market_data_subscriptions(Some(Arc::new(AtomicMap::new())));
        let instrument = btc_usd_instrument();
        handler.instruments.insert(instrument.id(), instrument);

        let snapshot = load_test_fixture("ws_l2_data_snapshot.json");
        assert!(handler.handle_text(&snapshot).is_none());
        assert!(handler.buffer.is_empty());
    }

    #[rstest]
    fn test_handle_text_drops_user_channel_when_account_id_unset() {
        let json = load_test_fixture("ws_user.json");
        let mut handler = test_handler();

        // account_id is intentionally left unset; events should be dropped
        assert!(handler.handle_text(&json).is_none());
        assert!(handler.buffer.is_empty());
    }

    #[rstest]
    fn test_handle_user_event_ignores_unrecognized_trigger_status() {
        let mut message: serde_json::Value =
            serde_json::from_str(&load_test_fixture("ws_user.json")).unwrap();
        let orders = message["events"][0]["orders"].as_array_mut().unwrap();
        let mut unrecognized = orders[0].clone();
        unrecognized["order_id"] = "unrecognized".into();
        unrecognized["trigger_status"] = "NEW_VALUE".into();
        orders.insert(0, unrecognized);
        let mut handler = test_handler();
        handler.set_account_id(AccountId::new("COINBASE-001"));
        handler
            .instruments
            .insert(btc_usd_instrument().id(), btc_usd_instrument());

        let first = handler.handle_text(&message.to_string());

        let mut reports: Vec<_> = first
            .into_iter()
            .chain(handler.buffer.drain(..).rev())
            .map(|msg| match msg {
                NautilusWsMessage::UserOrder(carrier) => carrier.report,
                other => panic!("expected UserOrder, was {other:?}"),
            })
            .collect();

        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].venue_order_id.as_str(), "unrecognized");
        reports[0].venue_order_id = reports[1].venue_order_id;
        reports[0].report_id = reports[1].report_id;
        reports[0].ts_init = reports[1].ts_init;
        assert_eq!(reports[0], reports[1]);
    }

    #[rstest]
    fn test_handle_user_event_isolates_invalid_order_ids() {
        let mut message: serde_json::Value =
            serde_json::from_str(&load_test_fixture("ws_user.json")).unwrap();
        let orders = message["events"][0]["orders"].as_array_mut().unwrap();
        let mut external = orders[0].clone();
        external["order_id"] = "external".into();
        external["client_order_id"] = "client-é".into();
        let mut invalid = orders[0].clone();
        invalid["order_id"] = "".into();
        orders.insert(0, external);
        orders.insert(0, invalid);
        let mut handler = test_handler();
        handler.set_account_id(AccountId::new("COINBASE-001"));
        handler
            .instruments
            .insert(btc_usd_instrument().id(), btc_usd_instrument());

        let first = handler.handle_text(&message.to_string());

        let ids: Vec<_> = first
            .into_iter()
            .chain(handler.buffer.drain(..).rev())
            .map(|msg| match msg {
                NautilusWsMessage::UserOrder(carrier) => (
                    carrier.report.venue_order_id.to_string(),
                    carrier.report.client_order_id.map(|id| id.to_string()),
                ),
                other => panic!("expected UserOrder, was {other:?}"),
            })
            .collect();

        assert_eq!(
            ids,
            [
                ("external".to_string(), None),
                (
                    "a1b2c3d4-e5f6-7890-abcd-ef1234567890".to_string(),
                    Some("11111-000000-000001".to_string()),
                ),
            ]
        );
    }

    #[rstest]
    fn test_handle_market_trades_skips_invalid_trade_id() {
        let mut message: serde_json::Value =
            serde_json::from_str(&load_test_fixture("ws_market_trades.json")).unwrap();
        message["events"][0]["trades"][0]["trade_id"] = "".into();
        let mut handler = test_handler();
        handler
            .instruments
            .insert(btc_usd_instrument().id(), btc_usd_instrument());

        let first = handler.handle_text(&message.to_string());

        let Some(NautilusWsMessage::Trade(trade)) = first else {
            panic!("expected Trade, was {first:?}");
        };

        assert_eq!(trade.trade_id.as_str(), "995098701");
        assert_eq!(trade.price, Price::from("68900.00"));
        assert_eq!(trade.size, Quantity::from("0.05000000"));
        assert!(handler.buffer.is_empty());
    }

    #[rstest]
    fn test_handle_user_event_emits_user_order_update() {
        use nautilus_model::{
            enums::{OrderSide, OrderStatus},
            identifiers::AccountId,
            types::Quantity,
        };

        use crate::common::enums::CoinbaseProductType;

        let json = load_test_fixture("ws_user.json");
        let mut handler = test_handler();
        handler.set_account_id(AccountId::new("COINBASE-001"));
        handler
            .instruments
            .insert(btc_usd_instrument().id(), btc_usd_instrument());

        let msg = handler
            .handle_text(&json)
            .expect("handler should emit a user-channel update");

        match msg {
            NautilusWsMessage::UserOrder(carrier) => {
                // Status report fields.
                assert_eq!(carrier.report.account_id.as_str(), "COINBASE-001");
                assert_eq!(carrier.report.instrument_id, btc_usd_instrument().id());
                assert_eq!(
                    carrier.report.venue_order_id.as_str(),
                    "a1b2c3d4-e5f6-7890-abcd-ef1234567890"
                );
                assert_eq!(
                    carrier.report.client_order_id.unwrap().as_str(),
                    "11111-000000-000001"
                );
                assert_eq!(carrier.report.order_side, OrderSide::Buy.into());
                assert_eq!(carrier.report.order_status, OrderStatus::Accepted);
                assert_eq!(carrier.report.filled_qty, Quantity::from("0.00000000"));
                assert_eq!(carrier.report.quantity, Quantity::from("0.00100000"));

                // Raw venue update fields.
                assert_eq!(carrier.update.product_id, "BTC-USD");
                assert_eq!(carrier.update.product_type, CoinbaseProductType::Spot);
                assert_eq!(carrier.update.cumulative_quantity, "0");
                assert_eq!(carrier.update.leaves_quantity, "0.001");

                // Carrier metadata.
                assert_eq!(carrier.instrument.id(), btc_usd_instrument().id());
                assert!(carrier.ts_event.as_u64() > 0);
            }
            other => panic!("expected UserOrder, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_text_emits_instrument_status_from_status_channel() {
        use nautilus_model::enums::MarketStatusAction;

        let json = r#"{
          "channel": "status",
          "client_id": "",
          "timestamp": "2023-02-09T20:29:49.753424311Z",
          "sequence_num": 0,
          "events": [
            {
              "type": "snapshot",
              "products": [
                {
                  "product_type": "SPOT",
                  "id": "BTC-USD",
                  "base_currency": "BTC",
                  "quote_currency": "USD",
                  "base_increment": "0.00000001",
                  "quote_increment": "0.01",
                  "display_name": "BTC/USD",
                  "status": "online",
                  "status_message": "",
                  "min_market_funds": "1"
                },
                {
                  "product_type": "SPOT",
                  "id": "ETH-USD",
                  "base_currency": "ETH",
                  "quote_currency": "USD",
                  "base_increment": "0.00000001",
                  "quote_increment": "0.01",
                  "display_name": "ETH/USD",
                  "status": "offline",
                  "status_message": "maintenance",
                  "min_market_funds": "1"
                }
              ]
            }
          ]
        }"#;
        let mut handler = test_handler();

        let first = handler
            .handle_text(json)
            .expect("status channel must emit InstrumentStatus");
        let NautilusWsMessage::InstrumentStatus(status) = first else {
            panic!("expected InstrumentStatus, was {first:?}");
        };
        assert_eq!(status.instrument_id, btc_usd_instrument().id());
        assert_eq!(status.action, MarketStatusAction::Trading);
        assert_eq!(status.is_trading, Some(true));
        assert!(status.reason.is_none());

        // The second product (ETH-USD offline) is buffered behind the BTC one.
        assert_eq!(handler.buffer.len(), 1);
        let NautilusWsMessage::InstrumentStatus(status) = handler.buffer.pop().unwrap() else {
            panic!("expected buffered InstrumentStatus");
        };
        assert_eq!(status.action, MarketStatusAction::Halt);
        assert_eq!(status.is_trading, Some(false));
        assert_eq!(
            status.reason.map(|s| s.to_string()),
            Some("maintenance".to_string())
        );
    }

    #[rstest]
    fn test_handle_l2_update_uses_batch_timestamp_for_all_deltas() {
        let json = load_test_fixture("ws_l2_data_update.json");
        let mut handler = test_handler();
        handler
            .instruments
            .insert(btc_usd_instrument().id(), btc_usd_instrument());

        let msg = handler
            .handle_text(&json)
            .expect("handler should emit deltas for a valid L2 update");

        let deltas = match msg {
            NautilusWsMessage::Deltas(d) => d,
            other => panic!("expected Deltas, was {other:?}"),
        };

        assert!(!deltas.deltas.is_empty());
        let expected_ts = deltas.deltas[0].ts_event;
        for delta in &deltas.deltas {
            assert_eq!(
                delta.ts_event, expected_ts,
                "all deltas in a batch must share ts_event"
            );
        }
    }

    #[rstest]
    fn test_handle_l2_update_uses_shared_definition_after_handler_creation() {
        let instruments = Arc::new(AtomicMap::new());
        let mut handler = test_handler().with_instruments(Arc::clone(&instruments));

        let InstrumentAny::CurrencyPair(mut instrument) = btc_usd_instrument() else {
            panic!("expected a currency pair");
        };

        instrument.price_precision = 3;
        instrument.price_increment = Price::from("0.001");
        instruments.insert(instrument.id, instrument.into());

        let frame = load_test_fixture("ws_l2_data_update.json");

        let Some(NautilusWsMessage::Deltas(deltas)) = handler.handle_text(&frame) else {
            panic!("expected deltas parsed with the shared definition");
        };

        assert!(!deltas.deltas.is_empty());

        for delta in &deltas.deltas {
            assert_eq!(delta.order.price.precision, 3);
        }
    }

    #[rstest]
    fn test_handle_l2_update_malformed_timestamp_falls_back_to_ts_init() {
        let json = load_test_fixture("ws_l2_data_update.json")
            .replace("2026-04-07T14:30:01.456789Z", "not-a-valid-timestamp");
        let mut handler = test_handler();
        handler
            .instruments
            .insert(btc_usd_instrument().id(), btc_usd_instrument());

        let msg = handler
            .handle_text(&json)
            .expect("handler should still emit deltas when timestamp is malformed");

        let deltas = match msg {
            NautilusWsMessage::Deltas(d) => d,
            other => panic!("expected Deltas, was {other:?}"),
        };

        assert!(!deltas.deltas.is_empty());
        for delta in &deltas.deltas {
            assert_eq!(
                delta.ts_event, delta.ts_init,
                "malformed timestamp must fall back to ts_init"
            );
        }
    }

    #[rstest]
    fn test_handle_text_emits_futures_balance_summary_snapshot() {
        use rust_decimal::Decimal;

        let json = r#"{
          "channel": "futures_balance_summary",
          "client_id": "",
          "timestamp": "2023-02-09T20:33:57.609931463Z",
          "sequence_num": 0,
          "events": [
            {
              "type": "snapshot",
              "fcm_balance_summary": {
                "futures_buying_power": "100.00",
                "total_usd_balance": "200.00",
                "cbi_usd_balance": "300.00",
                "cfm_usd_balance": "400.00",
                "total_open_orders_hold_amount": "500.00",
                "unrealized_pnl": "600.00",
                "daily_realized_pnl": "0",
                "initial_margin": "700.00",
                "available_margin": "800.00",
                "liquidation_threshold": "900.00",
                "liquidation_buffer_amount": "1000.00",
                "liquidation_buffer_percentage": "1000",
                "intraday_margin_window_measure": {
                  "margin_window_type": "FCM_MARGIN_WINDOW_TYPE_INTRADAY",
                  "margin_level": "MARGIN_LEVEL_TYPE_BASE",
                  "initial_margin": "100.00",
                  "maintenance_margin": "200.00",
                  "liquidation_buffer_percentage": "1000",
                  "total_hold": "100.00",
                  "futures_buying_power": "400.00"
                },
                "overnight_margin_window_measure": {
                  "margin_window_type": "FCM_MARGIN_WINDOW_TYPE_OVERNIGHT",
                  "margin_level": "MARGIN_LEVEL_TYPE_BASE",
                  "initial_margin": "300.00",
                  "maintenance_margin": "200.00",
                  "liquidation_buffer_percentage": "1000",
                  "total_hold": "-30.00",
                  "futures_buying_power": "2000.00"
                }
              }
            }
          ]
        }"#;
        let mut handler = test_handler();

        let msg = handler
            .handle_text(json)
            .expect("handler should emit a futures balance summary");

        match msg {
            NautilusWsMessage::FuturesBalanceSummary(summary) => {
                assert_eq!(summary.futures_buying_power, Decimal::from(100));
                assert_eq!(summary.total_usd_balance, Decimal::from(200));
                assert_eq!(summary.total_open_orders_hold_amount, Decimal::from(500));
                assert_eq!(summary.available_margin, Decimal::from(800));
                let intraday = &summary.intraday_margin_window_measure;
                assert_eq!(intraday.initial_margin, Decimal::from(100));
                assert_eq!(intraday.maintenance_margin, Decimal::from(200));
                let overnight = &summary.overnight_margin_window_measure;
                assert_eq!(overnight.initial_margin, Decimal::from(300));
                assert_eq!(overnight.maintenance_margin, Decimal::from(200));
                // `total_hold` carries negative values on the wire; ensure
                // the signed decimal survives the round trip.
                assert_eq!(overnight.total_hold, "-30".parse::<Decimal>().unwrap());
            }
            other => panic!("expected FuturesBalanceSummary, was {other:?}"),
        }
    }

    #[rstest]
    fn test_handle_text_routes_reconnected_sentinel() {
        let mut handler = test_handler();
        let result = handler.handle_text(RECONNECTED);
        assert!(matches!(result, Some(NautilusWsMessage::Reconnected)));
    }

    #[rstest]
    fn test_heartbeat_counter_tracks_sequence_and_detects_gaps() {
        let mut handler = test_handler();

        assert_eq!(handler.note_heartbeat_counter(42), None);
        assert_eq!(handler.last_heartbeat_counter, Some(42));
        assert_eq!(handler.note_heartbeat_counter(43), None);
        assert_eq!(handler.last_heartbeat_counter, Some(43));
        assert_eq!(handler.note_heartbeat_counter(45), Some((44, 45)));
        assert_eq!(handler.last_heartbeat_counter, Some(45));
        assert_eq!(handler.note_heartbeat_counter(40), Some((46, 40)));
        assert_eq!(handler.last_heartbeat_counter, Some(40));
    }

    #[rstest]
    fn test_handle_text_heartbeats_updates_counter_and_reconnect_resets_it() {
        let json = load_test_fixture("ws_heartbeats.json");
        let mut handler = test_handler();

        assert!(handler.handle_text(&json).is_none());
        assert_eq!(handler.last_heartbeat_counter, Some(42));

        let next = json
            .replace("\"heartbeat_counter\": 42", "\"heartbeat_counter\": 43")
            .replace("\"sequence_num\": 0", "\"sequence_num\": 1");
        assert!(handler.handle_text(&next).is_none());
        assert_eq!(handler.last_heartbeat_counter, Some(43));

        let result = handler.handle_text(RECONNECTED);
        assert!(matches!(result, Some(NautilusWsMessage::Reconnected)));
        assert_eq!(handler.last_heartbeat_counter, None);
    }

    fn eth_usd_instrument() -> InstrumentAny {
        let instrument_id = InstrumentId::new(Symbol::new("ETH-USD"), *COINBASE_VENUE);
        InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("ETH-USD"))
                .base_currency(Currency::get_or_create_crypto("ETH"))
                .quote_currency(Currency::get_or_create_crypto("USD"))
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00000001"))
                .min_quantity(Quantity::from("0.00000001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        )
    }

    fn capture_handler() -> FeedHandler {
        let handler = test_handler();
        for instrument in [btc_usd_instrument(), eth_usd_instrument()] {
            handler.instruments.insert(instrument.id(), instrument);
        }
        handler
    }

    fn capture_frames() -> Vec<String> {
        load_test_fixture("ws_l2_resubscribe_capture.jsonl")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    // Collects everything one frame produces, in emission order
    fn handle_frame(handler: &mut FeedHandler, text: &str) -> Vec<NautilusWsMessage> {
        let mut output: Vec<_> = handler.handle_text(text).into_iter().collect();
        while let Some(msg) = handler.buffer.pop() {
            output.push(msg);
        }
        output
    }

    fn is_gap(msg: &NautilusWsMessage) -> bool {
        matches!(msg, NautilusWsMessage::SequenceGap { .. })
    }

    // The capture interleaves two level2 books with trades, heartbeats, and subscription acks, and
    // includes a duplicate subscribe plus an unsubscribe and resubscribe of BTC-USD. One counter
    // numbers all of it, so none of it may read as a gap.
    #[rstest]
    fn test_capture_with_mixed_channels_reports_no_sequence_gaps() {
        let mut handler = capture_handler();
        let mut snapshots = Vec::new();
        let mut updates = 0;

        for frame in capture_frames() {
            for msg in handle_frame(&mut handler, &frame) {
                match msg {
                    NautilusWsMessage::Deltas(deltas)
                        if deltas.deltas[0].action == BookAction::Clear =>
                    {
                        snapshots.push(deltas.instrument_id.symbol.to_string());
                    }
                    NautilusWsMessage::Deltas(_) => updates += 1,
                    NautilusWsMessage::SequenceGap { expected, received } => {
                        panic!("false gap: expected {expected}, was {received}")
                    }
                    _ => {}
                }
            }
        }

        assert_eq!(snapshots, ["BTC-USD", "ETH-USD", "BTC-USD"]);
        assert!(updates > 200, "updates={updates}");
        assert_eq!(handler.highest_sequence_num, Some(300));
    }

    #[rstest]
    fn test_capture_matches_subscription_setup() {
        let setup: Vec<serde_json::Value> =
            serde_json::from_str(&load_test_fixture("ws_l2_resubscribe_subscriptions.json"))
                .unwrap();
        let frames = capture_frames();

        for step in setup {
            let ack = step["ack_sequence_num"].as_u64().unwrap();
            let frame: serde_json::Value =
                serde_json::from_str(&frames[usize::try_from(ack).unwrap()]).unwrap();

            assert_eq!(frame["sequence_num"], ack);
            assert_eq!(frame["channel"], "subscriptions", "{step}");
        }

        // The resubscribe snapshot arrives before its acknowledgement
        let snapshot: serde_json::Value = serde_json::from_str(&frames[281]).unwrap();
        assert_eq!(snapshot["events"][0]["type"], "snapshot");
        assert_eq!(snapshot["events"][0]["product_id"], "BTC-USD");
    }

    #[rstest]
    #[case::book_update(20)]
    #[case::heartbeat(16)]
    #[case::market_trades(19)]
    #[case::subscription_ack(105)]
    fn test_skipped_envelope_reports_gap_before_next_envelope(#[case] skipped: usize) {
        let mut handler = capture_handler();
        let frames = capture_frames();

        for frame in &frames[..skipped] {
            assert!(!handle_frame(&mut handler, frame).iter().any(is_gap));
        }

        let output = handle_frame(&mut handler, &frames[skipped + 1]);
        let skipped = skipped as u64;

        assert!(matches!(
            output.first(),
            Some(NautilusWsMessage::SequenceGap { expected, received })
                if *expected == skipped && *received == skipped + 1
        ));
        assert!(!output[1..].iter().any(is_gap));

        for frame in &frames[usize::try_from(skipped).unwrap() + 2..] {
            assert!(!handle_frame(&mut handler, frame).iter().any(is_gap));
        }
    }

    #[rstest]
    fn test_gap_precedes_deltas_of_revealing_envelope() {
        let mut handler = capture_handler();
        let frames = capture_frames();
        handle_frame(&mut handler, &frames[18]);

        // Frame 20 is a BTC-USD update, revealing the loss of frame 19
        let output = handle_frame(&mut handler, &frames[20]);

        assert_eq!(output.len(), 2);
        assert!(is_gap(&output[0]));
        assert!(matches!(output[1], NautilusWsMessage::Deltas(_)));
    }

    #[rstest]
    #[case::repeated(0)]
    #[case::backward_after_heartbeat(16)]
    fn test_obsolete_book_snapshot_reports_gap_without_deltas(#[case] latest: usize) {
        let mut handler = capture_handler();
        let frames = capture_frames();

        handle_frame(&mut handler, &frames[latest]);
        let obsolete = handle_frame(&mut handler, &frames[0]);
        let update = handle_frame(&mut handler, &frames[latest + 1]);

        assert!(matches!(
            obsolete[..],
            [NautilusWsMessage::SequenceGap {
                expected,
                received: 0
            }] if expected == (latest + 1) as u64
        ));
        assert!(matches!(update[..], [NautilusWsMessage::Deltas(_)]));
    }

    #[rstest]
    fn test_repeated_market_trade_envelope_reports_gap_before_trade_data() {
        let mut handler = capture_handler();
        let frames = capture_frames();

        handle_frame(&mut handler, &frames[19]);
        let repeated = handle_frame(&mut handler, &frames[19]);

        assert!(matches!(
            &repeated[..],
            [
                NautilusWsMessage::SequenceGap {
                    expected: 20,
                    received: 19
                },
                NautilusWsMessage::Trade(trade)
            ] if trade.trade_id.as_str() == "1104124447"
        ));
    }

    #[rstest]
    fn test_reconnect_resets_sequence_tracking() {
        let mut handler = capture_handler();
        let frames = capture_frames();

        for frame in &frames[..50] {
            handle_frame(&mut handler, frame);
        }

        assert_eq!(handler.highest_sequence_num, Some(49));

        let reconnected = handle_frame(&mut handler, RECONNECTED);
        assert!(matches!(reconnected[..], [NautilusWsMessage::Reconnected]));
        assert_eq!(handler.highest_sequence_num, None);

        // A new connection numbers its envelopes from zero again
        for frame in &frames[..20] {
            assert!(!handle_frame(&mut handler, frame).iter().any(is_gap));
        }

        assert_eq!(handler.highest_sequence_num, Some(19));
    }

    #[rstest]
    fn test_unparsed_envelope_still_advances_sequence() {
        let mut handler = capture_handler();
        let frames = capture_frames();
        handle_frame(&mut handler, &frames[0]);

        let unknown = r#"{"channel":"unknown","timestamp":"","sequence_num":1,"events":[]}"#;
        assert!(handle_frame(&mut handler, unknown).is_empty());
        assert!(!handle_frame(&mut handler, &frames[2]).iter().any(is_gap));

        let skipped = r#"{"channel":"unknown","timestamp":"","sequence_num":4,"events":[]}"#;
        assert!(matches!(
            handle_frame(&mut handler, skipped)[..],
            [NautilusWsMessage::SequenceGap {
                expected: 3,
                received: 4
            }]
        ));
    }

    #[rstest]
    fn test_venue_error_frame_surfaces_message_without_moving_sequence() {
        let mut handler = capture_handler();
        let frames = capture_frames();
        handle_frame(&mut handler, &frames[0]);

        let output = handle_frame(
            &mut handler,
            r#"{"type":"error","message":"rate limit exceeded"}"#,
        );

        assert!(matches!(
            &output[..],
            [NautilusWsMessage::Error(message)] if message == "rate limit exceeded"
        ));
        assert_eq!(handler.highest_sequence_num, Some(0));
        assert!(!handle_frame(&mut handler, &frames[1]).iter().any(is_gap));
    }

    #[rstest]
    fn test_signal_release_acquire_exits_handler_loop() {
        use std::sync::atomic::Ordering;

        let signal = Arc::new(AtomicBool::new(false));
        let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handler =
            FeedHandler::new(signal.clone(), cmd_rx, raw_rx, Arc::new(AtomicMap::new()));

        signal.store(true, Ordering::Release);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async { handler.next().await });
        assert!(result.is_none(), "{result:?}");
    }
}
