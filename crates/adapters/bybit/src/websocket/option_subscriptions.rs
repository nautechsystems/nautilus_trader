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

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use nautilus_core::UUID4;
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_network::{
    error::SendError,
    websocket::{SubscriptionState, WebSocketClient},
};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::{
    enums::BybitWsOperation,
    error::{BybitWsError, BybitWsResult},
    messages::{BybitSubscription, BybitWsSubscriptionOptionMsg},
};

const OPTION_ACK_TIMEOUT: Duration = Duration::from_secs(10);

// Option acknowledgements omit the operation and request ID. Match one reply per topic request,
// since a duplicate anonymous reply cannot be distinguished after a later request is sent.
pub(super) struct OptionSubscriptionSession {
    requests: Arc<Mutex<OptionSubscriptions>>,
    subscriptions: SubscriptionState,
    epoch: u64,
    ack_deadline: Option<tokio::time::Instant>,
}

impl OptionSubscriptionSession {
    pub(super) fn new(
        requests: Arc<Mutex<OptionSubscriptions>>,
        subscriptions: SubscriptionState,
    ) -> Self {
        Self {
            requests,
            subscriptions,
            epoch: 0,
            ack_deadline: None,
        }
    }

    pub(super) fn advance_epoch(&mut self, epoch: u64) -> bool {
        if epoch <= self.epoch {
            return false;
        }

        self.epoch = epoch;
        self.ack_deadline = None;
        true
    }

    pub(super) fn ack_deadline(&self) -> Option<tokio::time::Instant> {
        self.ack_deadline
    }

    pub(super) async fn send_queued(&mut self, ws_client: &WebSocketClient, topic: &str) {
        if ws_client.connection_epoch() != self.epoch || !ws_client.is_active() {
            return;
        }

        let (prepared, deadline) = {
            let mut requests = self.requests.lock();
            let prepared = requests.prepare(topic, &self.subscriptions);
            let deadline = requests.reconnect_deadline_for(topic);
            (prepared, deadline)
        };

        if let Some(deadline) = deadline
            && self.ack_deadline.is_none_or(|current| deadline < current)
        {
            self.ack_deadline = Some(deadline);
        }

        let Some((request, book_write)) = prepared else {
            return;
        };

        let payload = match serde_json::to_string(&request) {
            Ok(payload) => payload,
            Err(e) => {
                log::warn!(
                    "Failed to serialize option subscription operation: topic={topic}, error={e}"
                );

                if let Some(book_write) = book_write {
                    book_write.finish(Err(e.into()));
                }

                return;
            }
        };

        let result = ws_client
            .send_text_on_connection(payload, None, self.epoch)
            .await;

        if let Err(e) = &result {
            log::warn!("Failed to send option subscription operation: topic={topic}, error={e}");

            if deadline.is_some() && ws_client.connection_epoch() == self.epoch {
                _ = ws_client.request_reconnect();
            }
        }

        if let Some(book_write) = book_write {
            let reconnecting = ws_client.connection_epoch() != self.epoch
                || ws_client.connection_mode().is_reconnect();
            self.finish_book_write(topic, book_write, result, reconnecting);
        }
    }

    fn finish_book_write(
        &self,
        topic: &str,
        book_write: BookWrite,
        result: Result<(), SendError>,
        reconnecting: bool,
    ) {
        // The writer reports a failed transport write before publishing the reconnect.
        let connection_lost = matches!(
            result,
            Err(SendError::ConnectionChanged | SendError::BrokenPipe(_) | SendError::WriteTimeout)
        );

        if result.is_err() && (reconnecting || connection_lost) {
            self.requests.lock().retain_book_write(topic, book_write);
        } else {
            let result = result.map_err(|e| BybitWsError::Transport(e.to_string()));
            book_write.finish(result);
        }
    }

    pub(super) fn check_ack_deadline(&mut self, ws_client: &WebSocketClient) {
        let deadline = self.requests.lock().reconnect_deadline();
        self.ack_deadline = deadline.filter(|&deadline| deadline > tokio::time::Instant::now());

        if self.ack_deadline.is_none()
            && deadline.is_some()
            && ws_client.connection_epoch() == self.epoch
            && ws_client.request_reconnect()
        {
            log::warn!("Missing option subscription acknowledgement, reconnecting");
        }
    }

    pub(super) async fn handle_ack(
        &mut self,
        ws_client: &WebSocketClient,
        epoch: u64,
        response: &BybitWsSubscriptionOptionMsg,
    ) {
        let (topic, success) = match (
            response.data.success_topics.as_slice(),
            response.data.fail_topics.as_slice(),
        ) {
            ([topic], []) if response.success => (topic, true),
            ([], [topic]) => (topic, false),
            _ => {
                log::debug!("Ignoring ambiguous option subscription acknowledgement");
                return;
            }
        };

        let req_id = response.req_id.as_deref().filter(|id| !id.is_empty());
        self.acknowledge(
            ws_client,
            epoch,
            topic,
            response.op.as_ref(),
            req_id,
            success,
        )
        .await;
    }

    pub(super) async fn handle_legacy_ack(
        &mut self,
        ws_client: &WebSocketClient,
        epoch: u64,
        op: &BybitWsOperation,
        req_id: Option<&str>,
        reply_topic: Option<&str>,
        success: bool,
    ) {
        let Some(req_id) = req_id else {
            return;
        };

        let topic = self.requests.lock().topic_for_request(req_id);
        if let Some(topic) = topic
            && reply_topic.is_none_or(|reply_topic| reply_topic == topic)
        {
            self.acknowledge(ws_client, epoch, &topic, Some(op), Some(req_id), success)
                .await;
        }
    }

    async fn acknowledge(
        &mut self,
        ws_client: &WebSocketClient,
        epoch: u64,
        topic: &str,
        op: Option<&BybitWsOperation>,
        req_id: Option<&str>,
        success: bool,
    ) {
        if epoch != self.epoch || ws_client.connection_epoch() != epoch {
            return;
        }

        let has_queued =
            self.requests
                .lock()
                .acknowledge(topic, op, req_id, success, &self.subscriptions);
        if has_queued {
            self.send_queued(ws_client, topic).await;
        }
    }
}

impl Drop for OptionSubscriptionSession {
    fn drop(&mut self) {
        self.requests.lock().clear();
    }
}

#[derive(Debug, Default)]
pub(super) struct OptionSubscriptions {
    topics: HashMap<String, TopicSubscriptions>,
}

impl OptionSubscriptions {
    pub(super) fn enqueue(&mut self, topic: &str, operation: OptionSubscription) {
        let state = self.topics.entry(topic.to_string()).or_default();
        state.queued.push_back(operation);
        state.queued.retain(|operation| !operation.is_cancelled());

        // A quick removal and resubscribe needs both writes, even if a recovery is also queued
        if state.queued.len() > 2 {
            let replacement = state
                .queued
                .iter()
                .position(OptionSubscription::is_replacement);
            state.queued.remove(replacement.unwrap_or(0));
        }

        self.remove_completed(topic);
    }

    pub(super) fn discard_unsent_replay(&mut self, topic: &str) -> bool {
        let unsent = self.topics.get(topic).is_some_and(|state| {
            state.in_flight.is_none()
                && state.queued.len() == 1
                && matches!(state.queued.front(), Some(OptionSubscription::Replay(None)))
        });

        if unsent {
            self.topics.remove(topic);
        }

        unsent
    }

    fn prepare(
        &mut self,
        topic: &str,
        subscriptions: &SubscriptionState,
    ) -> Option<(BybitSubscription, Option<BookWrite>)> {
        let state = self.topics.get_mut(topic)?;
        if state.in_flight.is_some() {
            return None;
        }

        state.discard_cancelled_replacements(topic, subscriptions);

        let (op, book_write, replace, replay) = match state.queued.pop_front() {
            Some(OptionSubscription::Subscribe(book_write)) => {
                (BybitWsOperation::Subscribe, book_write, None, false)
            }
            Some(OptionSubscription::Unsubscribe) => {
                (BybitWsOperation::Unsubscribe, None, None, false)
            }
            Some(OptionSubscription::ReplaceBook { book_write, .. }) => {
                subscriptions.mark_failure(topic);
                (BybitWsOperation::Unsubscribe, None, Some(book_write), false)
            }
            Some(OptionSubscription::Replay(book_write)) => {
                (BybitWsOperation::Subscribe, book_write, None, true)
            }
            None => {
                self.remove_completed(topic);
                return None;
            }
        };

        let req_id = UUID4::new().to_string();

        let request = BybitSubscription {
            op: op.clone(),
            args: vec![topic.to_string()],
            req_id: Some(req_id.clone()),
        };

        state.in_flight = Some(SentSubscription {
            op,
            req_id,
            replace,
            deadline: tokio::time::Instant::now() + OPTION_ACK_TIMEOUT,
            replay,
        });

        Some((request, book_write))
    }

    fn acknowledge(
        &mut self,
        topic: &str,
        op: Option<&BybitWsOperation>,
        req_id: Option<&str>,
        success: bool,
        subscriptions: &SubscriptionState,
    ) -> bool {
        let Some(state) = self.topics.get_mut(topic) else {
            return false;
        };

        let Some(sent) = state.in_flight.take_if(|sent| sent.matches(op, req_id)) else {
            return false;
        };

        state.discard_cancelled_replacements(topic, subscriptions);
        if state.queued.is_empty() {
            state.apply_result(topic, sent, success, subscriptions);
        }

        let has_queued = !state.queued.is_empty();
        self.remove_completed(topic);
        has_queued
    }

    fn topic_for_request(&self, req_id: &str) -> Option<String> {
        self.topics.iter().find_map(|(topic, state)| {
            let sent = state.in_flight.as_ref()?;
            (sent.req_id == req_id).then(|| topic.clone())
        })
    }

    fn reconnect_deadline(&self) -> Option<tokio::time::Instant> {
        self.topics
            .values()
            .filter_map(TopicSubscriptions::reconnect_deadline)
            .min()
    }

    fn reconnect_deadline_for(&self, topic: &str) -> Option<tokio::time::Instant> {
        self.topics.get(topic)?.reconnect_deadline()
    }

    fn retain_book_write(&mut self, topic: &str, book_write: BookWrite) {
        if let Some(state) = self.topics.get_mut(topic) {
            state.queued.retain(|operation| !operation.is_cancelled());
            if state.queued.len() < 2 {
                state
                    .queued
                    .push_front(OptionSubscription::Replay(Some(book_write)));
            }
        }
    }

    pub(super) fn reset(&mut self, subscriptions: &SubscriptionState) -> Vec<String> {
        let mut previous = std::mem::take(&mut self.topics);
        let topics = subscriptions.reset_after_reconnect();
        for topic in &topics {
            let book_write = previous
                .remove(topic)
                .and_then(TopicSubscriptions::book_write_for_replay);
            self.enqueue(topic, OptionSubscription::Replay(book_write));
        }

        topics
    }

    pub(super) fn clear(&mut self) {
        self.topics.clear();
    }

    fn remove_completed(&mut self, topic: &str) {
        if self
            .topics
            .get(topic)
            .is_some_and(TopicSubscriptions::is_idle)
        {
            self.topics.remove(topic);
        }
    }
}

#[derive(Debug)]
pub(super) enum OptionSubscription {
    Subscribe(Option<BookWrite>),
    Unsubscribe,
    ReplaceBook {
        cancel: CancellationToken,
        book_write: BookWrite,
    },
    Replay(Option<BookWrite>),
}

impl OptionSubscription {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::ReplaceBook { cancel, .. } if cancel.is_cancelled())
    }

    fn is_replacement(&self) -> bool {
        matches!(self, Self::ReplaceBook { .. })
    }
}

#[derive(Debug)]
pub(super) struct BookWrite {
    pub(super) gate: SnapshotGate,
    pub(super) completion: tokio::sync::oneshot::Sender<BybitWsResult<()>>,
}

impl BookWrite {
    fn finish(self, result: BybitWsResult<()>) {
        if result.is_ok() {
            self.gate.open();
        }

        let _ = self.completion.send(result);
    }
}

#[derive(Debug, Default)]
struct TopicSubscriptions {
    queued: VecDeque<OptionSubscription>,
    in_flight: Option<SentSubscription>,
}

impl TopicSubscriptions {
    fn discard_cancelled_replacements(&mut self, topic: &str, subscriptions: &SubscriptionState) {
        self.queued.retain(|command| match command {
            OptionSubscription::ReplaceBook { cancel, .. } => {
                !cancel.is_cancelled() && subscriptions.get_reference_count(topic) > 0
            }
            _ => true,
        });
    }

    fn book_write_for_replay(self) -> Option<BookWrite> {
        for command in self.queued.into_iter().rev() {
            match command {
                OptionSubscription::Subscribe(Some(book_write))
                | OptionSubscription::Replay(Some(book_write)) => return Some(book_write),
                OptionSubscription::ReplaceBook { cancel, book_write }
                    if !cancel.is_cancelled() =>
                {
                    return Some(book_write);
                }
                OptionSubscription::Unsubscribe => return None,
                _ => {}
            }
        }

        self.in_flight.and_then(|sent| sent.replace)
    }

    fn apply_result(
        &mut self,
        topic: &str,
        sent: SentSubscription,
        success: bool,
        subscriptions: &SubscriptionState,
    ) {
        if let Some(book_write) = sent.replace {
            if success {
                self.queued
                    .push_back(OptionSubscription::Subscribe(Some(book_write)));
            } else {
                let e = BybitWsError::Transport(format!(
                    "Option book unsubscription rejected: {topic}"
                ));
                book_write.finish(Err(e));
            }

            return;
        }

        match (sent.op, success) {
            (BybitWsOperation::Subscribe, true) => {
                subscriptions.confirm_subscribe(topic);
                log::debug!("Option subscription confirmed: topic={topic}");
            }
            (BybitWsOperation::Subscribe, false) => {
                subscriptions.mark_failure(topic);
                log::warn!("Option subscription rejected: topic={topic}");
            }
            (BybitWsOperation::Unsubscribe, true) => {
                subscriptions.confirm_unsubscribe(topic);
                log::debug!("Option unsubscription confirmed: topic={topic}");
            }
            (BybitWsOperation::Unsubscribe, false) => {
                log::warn!("Option unsubscription rejected: topic={topic}");
            }
            _ => {}
        }
    }

    fn is_idle(&self) -> bool {
        self.in_flight.is_none() && self.queued.is_empty()
    }

    fn reconnect_deadline(&self) -> Option<tokio::time::Instant> {
        let sent = self.in_flight.as_ref()?;

        // A silent replay alone cannot put the connection in an endless reconnect loop
        (!sent.replay || !self.queued.is_empty()).then_some(sent.deadline)
    }
}

#[derive(Debug)]
struct SentSubscription {
    op: BybitWsOperation,
    req_id: String,
    replace: Option<BookWrite>,
    deadline: tokio::time::Instant,
    replay: bool,
}

impl SentSubscription {
    fn matches(&self, op: Option<&BybitWsOperation>, req_id: Option<&str>) -> bool {
        op.is_none_or(|op| *op == self.op) && req_id.is_none_or(|req_id| req_id == self.req_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::cancelled_before_enqueue(true)]
    #[case::cancelled_after_enqueue(false)]
    fn option_subscription_ack_cancelled_replacement_cannot_evict_removal(
        #[case] cancel_first: bool,
    ) {
        let topic = "orderbook.25.BTC-26MAR27-45000-C-USDT";
        let state = SubscriptionState::new('.');
        let mut requests = OptionSubscriptions::default();
        state.mark_unsubscribe(topic);
        requests.enqueue(topic, OptionSubscription::Unsubscribe);
        let (completion, _) = tokio::sync::oneshot::channel();

        let book_write = BookWrite {
            gate: SnapshotGate::default(),
            completion,
        };

        let cancel = CancellationToken::new();
        requests.enqueue(
            topic,
            OptionSubscription::ReplaceBook {
                cancel: cancel.clone(),
                book_write,
            },
        );

        if cancel_first {
            cancel.cancel();
        }

        assert!(state.add_reference(topic));
        state.mark_subscribe(topic);
        requests.enqueue(topic, OptionSubscription::Subscribe(None));
        cancel.cancel();

        let (first, _) = requests.prepare(topic, &state).unwrap();
        assert_eq!(first.op, BybitWsOperation::Unsubscribe);
        assert!(requests.acknowledge(topic, None, None, true, &state));
        let (second, _) = requests.prepare(topic, &state).unwrap();
        assert_eq!(second.op, BybitWsOperation::Subscribe);
    }

    #[rstest::rstest]
    fn option_subscription_ack_clears_removal_with_cancelled_book_replacement() {
        let topic = "orderbook.25.BTC-26MAR27-45000-C-USDT";
        let state = SubscriptionState::new('.');
        let mut requests = OptionSubscriptions::default();
        state.mark_unsubscribe(topic);
        requests.enqueue(topic, OptionSubscription::Unsubscribe);
        let (removal, _) = requests.prepare(topic, &state).unwrap();
        assert_eq!(removal.op, BybitWsOperation::Unsubscribe);

        let (completion, mut receiver) = tokio::sync::oneshot::channel();

        let book_write = BookWrite {
            gate: SnapshotGate::default(),
            completion,
        };

        let cancel = CancellationToken::new();
        requests.enqueue(
            topic,
            OptionSubscription::ReplaceBook {
                cancel: cancel.clone(),
                book_write,
            },
        );

        cancel.cancel();

        assert!(!requests.acknowledge(topic, None, None, true, &state));
        assert!(state.pending_unsubscribe_topics().is_empty());
        assert!(requests.prepare(topic, &state).is_none());
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn option_subscription_ack_missing_on_replay_reconnects_only_for_waiting_operation() {
        let topic = "tickers.BTC-26MAR27-45000-C-USDT";
        let state = SubscriptionState::new('.');
        let mut requests = OptionSubscriptions::default();
        assert!(state.add_reference(topic));
        state.mark_subscribe(topic);
        assert_eq!(requests.reset(&state), [topic]);
        let deadline = tokio::time::Instant::now() + OPTION_ACK_TIMEOUT;
        let (replay, _) = requests.prepare(topic, &state).unwrap();
        assert_eq!(replay.op, BybitWsOperation::Subscribe);

        assert_eq!(requests.reconnect_deadline(), None);
        assert!(state.remove_reference(topic));
        state.mark_unsubscribe(topic);
        assert!(!requests.discard_unsent_replay(topic));
        requests.enqueue(topic, OptionSubscription::Unsubscribe);
        assert_eq!(requests.reconnect_deadline(), Some(deadline));
        assert!(requests.prepare(topic, &state).is_none());
        assert_eq!(state.pending_unsubscribe_topics(), [topic]);

        assert!(requests.acknowledge(topic, None, None, true, &state));
        let (removal, _) = requests.prepare(topic, &state).unwrap();
        assert_eq!(removal.op, BybitWsOperation::Unsubscribe);
        assert!(!requests.acknowledge(topic, None, None, true, &state));
        assert!(state.pending_unsubscribe_topics().is_empty());
        assert!(state.all_topics().is_empty());
        assert_eq!(state.get_reference_count(topic), 0);
    }

    #[rstest::rstest]
    fn option_subscription_discards_unsent_replay() {
        let topic = "tickers.BTC-26MAR27-45000-C-USDT";
        let state = SubscriptionState::new('.');
        let mut requests = OptionSubscriptions::default();
        state.mark_subscribe(topic);
        assert_eq!(requests.reset(&state), [topic]);

        assert!(requests.discard_unsent_replay(topic));
        assert!(requests.prepare(topic, &state).is_none());
        assert!(!requests.discard_unsent_replay(topic));
    }

    #[tokio::test(start_paused = true)]
    async fn option_subscription_ack_reset_preserves_interrupted_book_write() {
        let topic = "orderbook.25.BTC-26MAR27-45000-C-USDT";
        let state = SubscriptionState::new('.');
        assert!(state.add_reference(topic));
        state.mark_subscribe(topic);
        state.confirm_subscribe(topic);
        let mut requests = OptionSubscriptions::default();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (completion, mut receiver) = tokio::sync::oneshot::channel();

        let book_write = BookWrite {
            gate: gate.clone(),
            completion,
        };

        let cancel = CancellationToken::new();
        requests.enqueue(
            topic,
            OptionSubscription::ReplaceBook { cancel, book_write },
        );

        let deadline = tokio::time::Instant::now() + OPTION_ACK_TIMEOUT;
        let (removal, _) = requests.prepare(topic, &state).unwrap();
        assert_eq!(removal.op, BybitWsOperation::Unsubscribe);
        assert_eq!(requests.reconnect_deadline(), Some(deadline));
        assert_eq!(requests.reset(&state), [topic]);
        let (replay, book_write) = requests.prepare(topic, &state).unwrap();

        assert_eq!(replay.op, BybitWsOperation::Subscribe);
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(gate.lock().is_closed());
        book_write.unwrap().finish(Ok(()));
        receiver.try_recv().unwrap().unwrap();
        assert!(!gate.lock().is_closed());
        assert_eq!(state.pending_subscribe_topics(), [topic]);
        assert_eq!(state.get_reference_count(topic), 1);
    }

    #[rstest::rstest]
    #[case::connection_changed(SendError::ConnectionChanged)]
    #[case::broken_pipe(SendError::BrokenPipe("test writer closed".to_string()))]
    #[case::write_timeout(SendError::WriteTimeout)]
    fn option_subscription_ack_connection_change_preserves_book_subscribe_write(
        #[case] write_failure: SendError,
    ) {
        let topic = "orderbook.25.BTC-26MAR27-45000-C-USDT";
        let state = SubscriptionState::new('.');
        assert!(state.add_reference(topic));
        state.mark_subscribe(topic);
        let gate = SnapshotGate::default();
        gate.lock().close();
        let (completion, mut receiver) = tokio::sync::oneshot::channel();

        let book_write = BookWrite {
            gate: gate.clone(),
            completion,
        };

        let requests = Arc::new(Mutex::new(OptionSubscriptions::default()));
        let session = OptionSubscriptionSession::new(Arc::clone(&requests), state.clone());
        requests
            .lock()
            .enqueue(topic, OptionSubscription::Subscribe(Some(book_write)));
        let (request, book_write) = requests.lock().prepare(topic, &state).unwrap();

        assert_eq!(request.op, BybitWsOperation::Subscribe);
        session.finish_book_write(topic, book_write.unwrap(), Err(write_failure), false);
        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        assert!(gate.lock().is_closed());

        assert_eq!(requests.lock().reset(&state), [topic]);
        let (request, book_write) = requests.lock().prepare(topic, &state).unwrap();
        session.finish_book_write(topic, book_write.unwrap(), Ok(()), false);

        assert_eq!(request.op, BybitWsOperation::Subscribe);
        receiver.try_recv().unwrap().unwrap();
        assert!(!gate.lock().is_closed());
        assert_eq!(state.pending_subscribe_topics(), [topic]);
    }
}
