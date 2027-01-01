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
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nautilus_common::{
    live::sender::EventSender,
    messages::{
        DataEvent,
        data::{DataRequestFailed, DataResponse},
    },
};
use nautilus_core::UUID4;
use nautilus_live::task::{TaskGroup, TaskSpawner};
use tokio_util::sync::CancellationToken;

pub(crate) fn spawn_request(
    command_tasks: &TaskGroup,
    sender: EventSender<DataEvent>,
    request_id: UUID4,
    description: &'static str,
    request: impl Future<Output = anyhow::Result<DataResponse>> + Send + 'static,
) -> anyhow::Result<()> {
    RequestCompletion::spawn(
        &command_tasks.spawner()?,
        sender,
        request_id,
        description,
        |cancel, completion| async move {
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(completion.cancellation_error()),
                result = request => result,
            };
            completion.complete(result);
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error("{error:#}")]
pub(crate) struct RequestFailure {
    error: anyhow::Error,
    response: Box<DataResponse>,
}

impl RequestFailure {
    pub(crate) fn with_response(error: anyhow::Error, response: DataResponse) -> Self {
        Self {
            error,
            response: Box::new(response),
        }
    }
}

pub(super) struct RequestCompletion {
    sender: EventSender<DataEvent>,
    request_id: UUID4,
    description: &'static str,
    pending: AtomicBool,
}

impl RequestCompletion {
    pub(super) fn spawn<F>(
        tasks: &TaskSpawner,
        sender: EventSender<DataEvent>,
        request_id: UUID4,
        description: &'static str,
        request: impl FnOnce(CancellationToken, Arc<Self>) -> F,
    ) -> anyhow::Result<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let completion = Arc::new(Self {
            sender,
            request_id,
            description,
            pending: AtomicBool::new(true),
        });

        let future = request(tasks.cancellation_token(), Arc::clone(&completion));

        let admission = tasks.spawn(future);

        // Keep the completion alive until admission decides whether the task owes a response
        if admission.is_err() {
            completion.pending.store(false, Ordering::Relaxed);
        }

        admission?;
        Ok(())
    }

    pub(super) fn complete(&self, result: anyhow::Result<DataResponse>) {
        if !self.pending.swap(false, Ordering::Relaxed) {
            return;
        }

        let event = match result {
            Ok(response) => DataEvent::Response(response),
            Err(e) => {
                let reason = format!("{e:#}");
                let response = e
                    .downcast::<RequestFailure>()
                    .ok()
                    .map(|failure| *failure.response);
                DataEvent::RequestFailed(DataRequestFailed {
                    request_id: self.request_id,
                    reason,
                    response,
                })
            }
        };

        if let Err(e) = self.sender.send(event) {
            log::error!(
                "Failed to complete Binance {} {}: {e}",
                self.description,
                self.request_id,
            );
        }
    }

    pub(super) fn cancellation_error(&self) -> anyhow::Error {
        anyhow::anyhow!("Binance {} cancelled", self.description)
    }
}

impl Drop for RequestCompletion {
    fn drop(&mut self) {
        if *self.pending.get_mut() {
            self.complete(Err(self.cancellation_error()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, time::Duration};

    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::cancelled(false, "Binance instrument request cancelled")]
    #[case::completed(true, "definition unavailable")]
    fn test_dropped_instrument_request_completion(
        #[case] completed: bool,
        #[case] expected_reason: &str,
    ) {
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let request_id = UUID4::new();

        let completion = RequestCompletion {
            sender: sender.into(),
            request_id,
            description: "instrument request",
            pending: AtomicBool::new(true),
        };

        if completed {
            completion.complete(Err(anyhow::anyhow!("definition unavailable")));
        }

        drop(completion);

        let DataEvent::RequestFailed(failure) = events.try_recv().unwrap() else {
            panic!("expected a terminal instrument request failure");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, expected_reason);
        assert!(failure.response.is_none());
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[rstest]
    fn test_stale_spawner_refuses_request_without_emitting_failure() {
        let group = TaskGroup::new();
        let tasks = group.spawner().unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        group.begin_shutdown();

        let error = RequestCompletion::spawn(
            &tasks,
            sender.into(),
            UUID4::new(),
            "book snapshot request",
            |_, completion| async move {
                completion.complete(Err(completion.cancellation_error()));
            },
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "task group admission is closed");
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Disconnected,
        );
    }

    #[tokio::test]
    async fn test_forced_shutdown_completes_dropped_request() {
        let group = TaskGroup::new();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let (started, start) = tokio::sync::oneshot::channel();
        let request_id = UUID4::new();

        RequestCompletion::spawn(
            &group.spawner().unwrap(),
            sender.clone().into(),
            request_id,
            "book snapshot request",
            |_, completion| async move {
                started.send(()).unwrap();
                pending::<()>().await;
                drop(completion);
            },
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .unwrap()
            .unwrap();
        group.abort();
        group
            .finish_shutdown(Duration::from_secs(1), Duration::from_secs(2))
            .await
            .unwrap();

        let DataEvent::RequestFailed(failure) = events.try_recv().unwrap() else {
            panic!("Expected a cancelled book snapshot request");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(failure.reason, "Binance book snapshot request cancelled");
        assert!(failure.response.is_none());
        assert_eq!(
            events.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty,
        );
    }
}
