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

//! Single-owner catalog worker for serialized query/write access.

use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError},
    thread::{self, JoinHandle},
    time::Instant,
};

use ahash::AHashMap;
use nautilus_common::live::block_in_place_on_nautilus;
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    data::{DataBatch, NautilusDataType},
    instruments::InstrumentAny,
};

use super::{
    traits::DataCatalog,
    types::{CatalogInstrumentQuery, CatalogQuery},
};
use crate::{catalog::session::DataBatchQueryResult, common::coverage::CoverageIntervals};

type Reply<T> = Sender<T>;
type MissingIntervalsByIdentifier = AHashMap<String, Vec<(u64, u64)>>;
type CoverageIntervalsByIdentifier = AHashMap<String, CoverageIntervals>;

/// Commands buffered before senders block.
///
/// The queue is bounded so a producer that outruns the catalog backend applies backpressure
/// instead of growing without limit. Both `write_async` and `query_batch_async` block once it is
/// full.
const COMMAND_QUEUE_CAPACITY: usize = 10;

/// Query sessions the worker keeps open at once.
///
/// Each open session holds its backend query state until it is drained or closed, so the count is
/// bounded to turn a caller that never closes sessions into an error instead of an unbounded leak.
const MAX_OPEN_SESSIONS: usize = 64;

#[derive(Debug)]
pub struct CatalogWriteJob {
    pub data: DataBatch,
    pub start: Option<UnixNanos>,
    pub end: Option<UnixNanos>,
    pub params: Option<Params>,
}

pub enum CatalogCommand {
    QueryLastTimestamp {
        data_type: NautilusDataType,
        identifier: Option<String>,
        reply: Reply<anyhow::Result<Option<u64>>>,
    },
    GetMissingIntervals {
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifier: Option<String>,
        reply: Reply<anyhow::Result<Vec<(u64, u64)>>>,
    },
    GetMissingIntervalsForIdentifiers {
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifiers: Vec<String>,
        reply: Reply<anyhow::Result<MissingIntervalsByIdentifier>>,
    },
    GetCoverageIntervalsForIdentifiers {
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifiers: Vec<String>,
        reply: Reply<anyhow::Result<CoverageIntervalsByIdentifier>>,
    },
    QueryBatch {
        query: CatalogQuery,
        reply: Reply<anyhow::Result<DataBatch>>,
    },
    QueryBatchAsync {
        query: CatalogQuery,
        on_complete: Box<dyn FnOnce(anyhow::Result<DataBatch>) + Send>,
    },
    OpenSession {
        query: CatalogQuery,
        chunk_size: Option<usize>,
        reply: Reply<anyhow::Result<UUID4>>,
    },
    PullSession {
        session_id: UUID4,
        reply: Reply<anyhow::Result<Option<DataBatch>>>,
    },
    PullSessionAsync {
        session_id: UUID4,
        on_complete: Box<dyn FnOnce(anyhow::Result<Option<DataBatch>>) + Send>,
    },
    CloseSession {
        session_id: UUID4,
        reply: Reply<anyhow::Result<bool>>,
    },
    QueryInstruments {
        query: CatalogInstrumentQuery,
        reply: Reply<anyhow::Result<Vec<InstrumentAny>>>,
    },
    Write {
        job: CatalogWriteJob,
        reply: Reply<anyhow::Result<()>>,
    },
    WriteAsync {
        job: CatalogWriteJob,
    },
    WriteInstruments {
        instruments: Vec<InstrumentAny>,
        reply: Reply<anyhow::Result<()>>,
    },
    WriteInstrumentsAsync {
        instruments: Vec<InstrumentAny>,
    },
    Flush {
        reply: Reply<anyhow::Result<()>>,
    },
    Shutdown,
}

/// Serializes catalog work on a bounded queue owned by one worker thread.
///
/// Asynchronous queries deliver their result through callbacks, but submitting work can block when
/// the queue is full. Close and shutdown wait behind in-flight backend operations; dropping the
/// worker joins its thread. Caller-side timeouts do not cancel backend queries.
#[derive(Debug)]
pub struct CatalogWorker {
    sender: SyncSender<CatalogCommand>,
    handle: Option<JoinHandle<()>>,
}

#[expect(
    clippy::missing_errors_doc,
    reason = "Worker methods forward channel and catalog errors directly"
)]
impl CatalogWorker {
    /// Starts the catalog worker.
    ///
    /// # Panics
    ///
    /// Panics if the operating system cannot start the worker thread.
    #[must_use]
    pub fn start(catalog: DataCatalog) -> Self {
        Self::spawn(catalog, true).expect("catalog worker thread starts")
    }

    /// Starts a worker that opens sessions directly on the supplied independent query catalog.
    ///
    /// # Errors
    ///
    /// Returns an error if the operating system cannot start the worker thread.
    pub fn try_start_for_reads(catalog: DataCatalog) -> std::io::Result<Self> {
        Self::spawn(catalog, false)
    }

    fn spawn(mut catalog: DataCatalog, fork_sessions: bool) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(COMMAND_QUEUE_CAPACITY);

        let handle = thread::Builder::new()
            .spawn(move || run_catalog_worker(&mut catalog, receiver, fork_sessions))?;

        Ok(Self {
            sender,
            handle: Some(handle),
        })
    }

    fn send(&self, command: CatalogCommand) -> anyhow::Result<()> {
        self.sender.send(command).map_err(|_| {
            anyhow::anyhow!("Catalog worker thread has stopped, so the command cannot be sent")
        })
    }

    fn send_with_reply<T>(
        &self,
        command: impl FnOnce(Reply<anyhow::Result<T>>) -> CatalogCommand,
    ) -> anyhow::Result<T> {
        let (reply, receiver) = mpsc::channel();
        self.send(command(reply))?;
        receiver.recv().map_err(|_| {
            anyhow::anyhow!("Catalog worker thread stopped before replying to the command")
        })?
    }

    pub fn query_last_timestamp(
        &self,
        data_type: NautilusDataType,
        identifier: Option<String>,
    ) -> anyhow::Result<Option<u64>> {
        self.send_with_reply(|reply| CatalogCommand::QueryLastTimestamp {
            data_type,
            identifier,
            reply,
        })
    }

    pub fn get_missing_intervals(
        &self,
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifier: Option<String>,
    ) -> anyhow::Result<Vec<(u64, u64)>> {
        self.send_with_reply(|reply| CatalogCommand::GetMissingIntervals {
            start,
            end,
            data_type,
            identifier,
            reply,
        })
    }

    pub fn get_missing_intervals_for_identifiers(
        &self,
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifiers: Vec<String>,
    ) -> anyhow::Result<MissingIntervalsByIdentifier> {
        self.send_with_reply(|reply| CatalogCommand::GetMissingIntervalsForIdentifiers {
            start,
            end,
            data_type,
            identifiers,
            reply,
        })
    }

    pub fn get_coverage_intervals_for_identifiers(
        &self,
        start: UnixNanos,
        end: UnixNanos,
        data_type: NautilusDataType,
        identifiers: Vec<String>,
    ) -> anyhow::Result<CoverageIntervalsByIdentifier> {
        self.send_with_reply(|reply| CatalogCommand::GetCoverageIntervalsForIdentifiers {
            start,
            end,
            data_type,
            identifiers,
            reply,
        })
    }

    pub fn query_batch(&self, query: CatalogQuery) -> anyhow::Result<DataBatch> {
        self.send_with_reply(|reply| CatalogCommand::QueryBatch { query, reply })
    }

    /// Enqueues a batch query and invokes `on_complete` with the result on the
    /// worker thread, without blocking the caller.
    pub fn query_batch_async(
        &self,
        query: CatalogQuery,
        on_complete: Box<dyn FnOnce(anyhow::Result<DataBatch>) + Send>,
    ) -> anyhow::Result<()> {
        self.send(CatalogCommand::QueryBatchAsync { query, on_complete })
    }

    // panics-doc-ok (transitive via block_in_place_on_nautilus)
    /// Opens a session without waiting for queue space and reads until `deadline`.
    ///
    /// Calls `accept` on the calling thread before pulling the next batch. An error closes
    /// the session and stops the read.
    /// A [`CatalogReadTimeout`] can leave a read in progress. Abandon the dedicated worker
    /// to release the caller without waiting for that read.
    ///
    /// # Errors
    ///
    /// Returns an error if submission fails, the catalog cannot open or read the session,
    /// or `accept` fails.
    ///
    /// # Panics
    ///
    /// Panics if called from a Tokio `LocalSet` driven on a Nautilus runtime thread.
    pub fn try_read_batches(
        &self,
        query: CatalogQuery,
        deadline: Instant,
        mut accept: impl FnMut(DataBatch) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let session = self.send_before(deadline, |reply| CatalogCommand::OpenSession {
            query,
            chunk_size: None,
            reply,
        })?;

        let mut read = CatalogReadSession {
            worker: self,
            session: Some(session),
        };

        loop {
            match self.send_before(deadline, |reply| CatalogCommand::PullSession {
                session_id: session,
                reply,
            }) {
                Ok(Some(batch)) => {
                    if let Err(accept_error) = accept(batch) {
                        let closed =
                            self.send_before(deadline, |reply| CatalogCommand::CloseSession {
                                session_id: session,
                                reply,
                            });

                        if !matches!(&closed, Err(e) if e.is::<CatalogQueueFull>()) {
                            read.session = None;
                        }

                        if let Err(e) = closed
                            && e.is::<CatalogReadTimeout>()
                        {
                            return Err(e);
                        }

                        return Err(accept_error);
                    }
                }
                result => {
                    if !matches!(&result, Err(e) if e.is::<CatalogQueueFull>()) {
                        read.session = None;
                    }

                    return result.map(|_| ());
                }
            }
        }
    }

    /// Releases a dedicated read worker without waiting for a stalled backend call.
    ///
    /// The thread exits after the call returns and releases its catalog and sessions.
    pub fn abandon(mut self) {
        drop(self.handle.take());
    }

    fn send_before<T>(
        &self,
        deadline: Instant,
        command: impl FnOnce(Reply<anyhow::Result<T>>) -> CatalogCommand,
    ) -> anyhow::Result<T> {
        block_in_place_on_nautilus(|| {
            let now = Instant::now(); // dst-ok: wall-clock deadline for a channel wait
            if now >= deadline {
                return Err(CatalogReadTimeout.into());
            }

            let (reply, result) = mpsc::channel();
            self.sender.try_send(command(reply)).map_err(|e| match e {
                TrySendError::Full(_) => CatalogQueueFull.into(),
                TrySendError::Disconnected(_) => anyhow::anyhow!("Catalog worker has stopped"),
            })?;

            let remaining = deadline.saturating_duration_since(Instant::now()); // dst-ok: wall-clock channel wait
            let result = result.recv_timeout(remaining);
            let received_at = Instant::now(); // dst-ok: reject late channel replies
            if received_at >= deadline {
                return Err(CatalogReadTimeout.into());
            }

            result.map_err(|e| match e {
                RecvTimeoutError::Timeout => CatalogReadTimeout.into(),
                RecvTimeoutError::Disconnected => {
                    anyhow::anyhow!("Catalog worker stopped before replying to the read")
                }
            })?
        })
    }

    pub fn open_session(
        &self,
        query: CatalogQuery,
        chunk_size: Option<usize>,
    ) -> anyhow::Result<UUID4> {
        self.send_with_reply(|reply| CatalogCommand::OpenSession {
            query,
            chunk_size,
            reply,
        })
    }

    pub fn pull_session(&self, session_id: UUID4) -> anyhow::Result<Option<DataBatch>> {
        self.send_with_reply(|reply| CatalogCommand::PullSession { session_id, reply })
    }

    /// Enqueues one session pull and invokes `on_complete` on the catalog worker.
    pub fn pull_session_async(
        &self,
        session_id: UUID4,
        on_complete: Box<dyn FnOnce(anyhow::Result<Option<DataBatch>>) + Send>,
    ) -> anyhow::Result<()> {
        self.send(CatalogCommand::PullSessionAsync {
            session_id,
            on_complete,
        })
    }

    /// Closes a session, returning whether it was still open.
    pub fn close_session(&self, session_id: UUID4) -> anyhow::Result<bool> {
        self.send_with_reply(|reply| CatalogCommand::CloseSession { session_id, reply })
    }

    pub fn query_instruments(
        &self,
        query: CatalogInstrumentQuery,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        self.send_with_reply(|reply| CatalogCommand::QueryInstruments { query, reply })
    }

    pub fn write(&self, job: CatalogWriteJob) -> anyhow::Result<()> {
        self.send_with_reply(|reply| CatalogCommand::Write { job, reply })
    }

    pub fn write_async(&self, job: CatalogWriteJob) -> anyhow::Result<()> {
        self.send(CatalogCommand::WriteAsync { job })
    }

    pub fn write_instruments(&self, instruments: Vec<InstrumentAny>) -> anyhow::Result<()> {
        self.send_with_reply(|reply| CatalogCommand::WriteInstruments { instruments, reply })
    }

    pub fn write_instruments_async(&self, instruments: Vec<InstrumentAny>) -> anyhow::Result<()> {
        self.send(CatalogCommand::WriteInstrumentsAsync { instruments })
    }

    pub fn flush(&self) -> anyhow::Result<()> {
        self.send_with_reply(|reply| CatalogCommand::Flush { reply })
    }
}

impl Drop for CatalogWorker {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.sender.send(CatalogCommand::Shutdown);
            let _ = handle.join();
        }
    }
}

/// The wall-clock deadline for a catalog worker read elapsed.
#[derive(Debug, thiserror::Error)]
#[error("Timed out waiting for a catalog worker read")]
pub struct CatalogReadTimeout;

#[derive(Debug, thiserror::Error)]
#[error("Catalog worker command queue is full")]
struct CatalogQueueFull;

struct CatalogReadSession<'a> {
    worker: &'a CatalogWorker,
    session: Option<UUID4>,
}

impl Drop for CatalogReadSession<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.session {
            let _ = block_in_place_on_nautilus(|| self.worker.close_session(session));
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    reason = "The worker thread owns the receiver for its whole lifetime"
)]
fn run_catalog_worker(
    catalog: &mut DataCatalog,
    receiver: Receiver<CatalogCommand>,
    fork_sessions: bool,
) {
    let mut async_errors: Vec<anyhow::Error> = Vec::new();
    let mut sessions: AHashMap<UUID4, DataBatchQueryResult> = AHashMap::new();

    while let Ok(command) = receiver.recv() {
        match command {
            CatalogCommand::QueryLastTimestamp {
                data_type,
                identifier,
                reply,
            } => {
                let result = catalog.query_last_timestamp(data_type, identifier.as_deref());
                let _ = reply.send(result);
            }
            CatalogCommand::GetMissingIntervals {
                start,
                end,
                data_type,
                identifier,
                reply,
            } => {
                let result = catalog.get_missing_intervals_for_request(
                    start,
                    end,
                    data_type,
                    identifier.as_deref(),
                );
                let _ = reply.send(result);
            }
            CatalogCommand::GetMissingIntervalsForIdentifiers {
                start,
                end,
                data_type,
                identifiers,
                reply,
            } => {
                let result = catalog.get_missing_intervals_for_identifiers(
                    start,
                    end,
                    data_type,
                    &identifiers,
                );
                let _ = reply.send(result);
            }
            CatalogCommand::GetCoverageIntervalsForIdentifiers {
                start,
                end,
                data_type,
                identifiers,
                reply,
            } => {
                let result = catalog.get_coverage_intervals_for_identifiers(
                    start,
                    end,
                    data_type,
                    &identifiers,
                );
                let _ = reply.send(result);
            }
            CatalogCommand::QueryBatch { query, reply } => {
                let result = catalog.query_batch(&query);
                let _ = reply.send(result);
            }
            CatalogCommand::QueryBatchAsync { query, on_complete } => {
                let result = catalog.query_batch(&query);
                on_complete(result);
            }
            CatalogCommand::OpenSession {
                query,
                chunk_size,
                reply,
            } => {
                let result = if sessions.len() >= MAX_OPEN_SESSIONS {
                    Err(anyhow::anyhow!(
                        "Catalog session limit of {MAX_OPEN_SESSIONS} reached; close finished sessions before opening more",
                    ))
                } else {
                    open_query_session(catalog, &query, chunk_size, fork_sessions).map(|session| {
                        let session_id = UUID4::new();
                        sessions.insert(session_id, session);
                        session_id
                    })
                };

                let _ = reply.send(result);
            }
            CatalogCommand::PullSession { session_id, reply } => {
                let result = pull_session(&mut sessions, session_id);
                let _ = reply.send(result);
            }
            CatalogCommand::PullSessionAsync {
                session_id,
                on_complete,
            } => {
                on_complete(pull_session(&mut sessions, session_id));
            }
            CatalogCommand::CloseSession { session_id, reply } => {
                let closed = sessions.remove(&session_id).is_some();
                let _ = reply.send(Ok(closed));
            }
            CatalogCommand::QueryInstruments { query, reply } => {
                let result = catalog.instruments(&query);
                let _ = reply.send(result);
            }
            CatalogCommand::Write { job, reply } => {
                let result = catalog.write_data_batch(&job.data, job.start, job.end, job.params);
                let _ = reply.send(result);
            }
            CatalogCommand::WriteAsync { job } => {
                let len = job.data.len();
                match catalog.write_data_batch(&job.data, job.start, job.end, job.params) {
                    Ok(()) => log::info!("Catalog worker wrote {len} data rows"),
                    Err(e) => {
                        log::error!("Catalog worker failed to write {len} data rows: {e}");
                        async_errors.push(e);
                    }
                }
            }
            CatalogCommand::WriteInstruments { instruments, reply } => {
                let result = catalog.write_instruments(&instruments);
                let _ = reply.send(result);
            }
            CatalogCommand::WriteInstrumentsAsync { instruments } => {
                let len = instruments.len();
                match catalog.write_instruments(&instruments) {
                    Ok(()) => log::info!("Catalog worker wrote {len} instruments"),
                    Err(e) => {
                        log::error!("Catalog worker failed to write {len} instruments: {e}");
                        async_errors.push(e);
                    }
                }
            }
            CatalogCommand::Flush { reply } => {
                let _ = reply.send(drain_async_errors(&mut async_errors));
            }
            CatalogCommand::Shutdown => break,
        }
    }
}

fn open_query_session(
    catalog: &mut DataCatalog,
    query: &CatalogQuery,
    chunk_size: Option<usize>,
    fork_sessions: bool,
) -> anyhow::Result<DataBatchQueryResult> {
    let mut fork = if fork_sessions {
        catalog.fork_query_catalog()?
    } else {
        None
    };

    let catalog = fork.as_mut().unwrap_or(catalog);
    catalog.reset_session();
    catalog.query_batch_session(query, chunk_size)
}

fn drain_async_errors(errors: &mut Vec<anyhow::Error>) -> anyhow::Result<()> {
    let failures = errors.len();
    let details = errors
        .iter()
        .map(|e| format!("{e:#}"))
        .collect::<Vec<_>>()
        .join("; ");

    let Some(first) = errors.drain(..).next() else {
        return Ok(());
    };

    if failures == 1 {
        return Err(first);
    }

    Err(first.context(format!(
        "{failures} asynchronous catalog writes failed: {details}"
    )))
}

fn pull_session(
    sessions: &mut AHashMap<UUID4, DataBatchQueryResult>,
    session_id: UUID4,
) -> anyhow::Result<Option<DataBatch>> {
    let result = sessions
        .get_mut(&session_id)
        .ok_or_else(|| anyhow::anyhow!("Catalog session {session_id} is not open"))?
        .next_batch();

    if !matches!(result, Ok(Some(_))) {
        sessions.remove(&session_id);
    }

    result
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use nautilus_core::ClosedInterval;
    use nautilus_model::{
        data::{Data, NautilusRecordType, QuoteTick},
        identifiers::InstrumentId,
        instruments::stubs::audusd_sim,
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::*;
    use crate::catalog::{
        session::{DataBatchQuery, TypedDataBatchSession},
        traits::{CatalogReader, CatalogWriter, RecordBatch},
    };

    struct FailingSession;

    impl DataBatchQuery for FailingSession {
        fn next_batch(&mut self) -> anyhow::Result<Option<DataBatch>> {
            anyhow::bail!("session decode failure")
        }
    }

    fn stub_quote() -> QuoteTick {
        QuoteTick::new(
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            Price::from("1987.0"),
            Price::from("1988.0"),
            Quantity::from("100"),
            Quantity::from("100"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        )
    }

    #[derive(Debug)]
    struct StubCatalog {
        fail: bool,
        query_thread: Arc<Mutex<Option<thread::ThreadId>>>,
    }

    impl CatalogReader for StubCatalog {
        fn reset_session(&mut self) {}

        fn instruments(
            &mut self,
            _query: &CatalogInstrumentQuery,
        ) -> anyhow::Result<Vec<InstrumentAny>> {
            Ok(Vec::new())
        }

        fn query_batch(&mut self, _query: &CatalogQuery) -> anyhow::Result<DataBatch> {
            *self.query_thread.lock().unwrap() = Some(thread::current().id());

            if self.fail {
                anyhow::bail!("stub query failure");
            }

            Ok(DataBatch::Quote(vec![stub_quote()].into()))
        }

        fn query_batch_session(
            &mut self,
            _query: &CatalogQuery,
            chunk_size: Option<usize>,
        ) -> anyhow::Result<DataBatchQueryResult> {
            *self.query_thread.lock().unwrap() = Some(thread::current().id());

            if self.fail {
                anyhow::bail!("stub query failure");
            }

            Ok(Box::new(TypedDataBatchSession::from_vec(
                vec![stub_quote()],
                chunk_size,
            )))
        }
    }

    impl CatalogWriter for StubCatalog {
        fn write_instruments(&mut self, _instruments: &[InstrumentAny]) -> anyhow::Result<()> {
            if self.fail {
                anyhow::bail!("stub instrument write failure");
            }

            Ok(())
        }

        fn write_data(
            &mut self,
            _data: &[Data],
            _start: Option<UnixNanos>,
            _end: Option<UnixNanos>,
            params: Option<Params>,
        ) -> anyhow::Result<()> {
            if self.fail {
                let message = params
                    .as_ref()
                    .and_then(|params| params.get_str("test_error"))
                    .unwrap_or("stub write failure");
                anyhow::bail!(message.to_string());
            }

            Ok(())
        }

        fn write_records(
            &mut self,
            _record_type: NautilusRecordType,
            _batches: &[RecordBatch],
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn record_empty_coverage(
            &mut self,
            _data_type: NautilusDataType,
            _identifier: Option<&str>,
            _start: UnixNanos,
            _end: UnixNanos,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn stub_query() -> CatalogQuery {
        CatalogQuery::new(NautilusDataType::QuoteTick)
    }

    #[rstest]
    fn test_query_batch_async_invokes_callback_on_worker_thread() {
        let query_thread = Arc::new(Mutex::new(None));

        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: query_thread.clone(),
        }));

        let (tx, rx) = mpsc::channel();
        worker
            .query_batch_async(
                stub_query(),
                Box::new(move |result| {
                    let _ = tx.send((thread::current().id(), result.map(|batch| batch.len())));
                }),
            )
            .unwrap();

        let (callback_thread, result) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("callback was not invoked");
        assert_eq!(result.unwrap(), 1);
        assert_ne!(callback_thread, thread::current().id());
        assert_eq!(Some(callback_thread), *query_thread.lock().unwrap());
    }

    #[rstest]
    fn test_query_batch_async_passes_query_error_to_callback() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: true,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        let (tx, rx) = mpsc::channel();
        worker
            .query_batch_async(
                stub_query(),
                Box::new(move |result| {
                    let _ = tx.send(result.map(|batch| batch.len()));
                }),
            )
            .unwrap();

        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("callback was not invoked");
        assert_eq!(result.unwrap_err().to_string(), "stub query failure");
    }

    #[rstest]
    fn test_worker_owns_and_pulls_catalog_session() {
        let query_thread = Arc::new(Mutex::new(None));

        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: query_thread.clone(),
        }));

        let session_id = worker.open_session(stub_query(), Some(1)).unwrap();
        let batch = worker.pull_session(session_id).unwrap().unwrap();
        let complete = worker.pull_session(session_id).unwrap();
        let closed = worker.pull_session(session_id).unwrap_err();

        assert_eq!(batch.len(), 1);
        assert!(complete.is_none());
        assert_eq!(
            closed.to_string(),
            format!("Catalog session {session_id} is not open")
        );
        assert_ne!(*query_thread.lock().unwrap(), Some(thread::current().id()));
    }

    #[rstest]
    fn test_worker_reader_rejects_saturation_and_leaves_worker_available_between_pulls() {
        let calls = Arc::new(Mutex::new(Vec::new()));

        let worker = CatalogWorker::try_start_for_reads(Box::new(RecordingCatalog {
            calls: calls.clone(),
            fork: true,
            ..Default::default()
        }))
        .unwrap();

        let (started, wait_started) = mpsc::channel();
        let (release, wait_release) = mpsc::channel();
        worker
            .query_batch_async(
                stub_query(),
                Box::new(move |_| {
                    started.send(()).unwrap();
                    let _ = wait_release.recv_timeout(Duration::from_secs(5));
                }),
            )
            .unwrap();

        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();

        for _ in 0..COMMAND_QUEUE_CAPACITY {
            worker
                .query_batch_async(stub_query(), Box::new(|_| ()))
                .unwrap();
        }

        let saturated = worker
            .try_read_batches(
                stub_query(),
                Instant::now() + Duration::from_secs(5),
                |_| panic!("Saturated read accepted a batch"),
            )
            .unwrap_err();
        release.send(()).unwrap();
        worker.flush().unwrap();

        let mut batches = Vec::new();
        worker
            .try_read_batches(
                stub_query(),
                Instant::now() + Duration::from_secs(5),
                |batch| {
                    batches.push(batch.to_data_vec_for_compat());
                    let (reply, result) = mpsc::channel();
                    worker.query_batch_async(
                        stub_query(),
                        Box::new(move |batch| {
                            reply.send(batch).unwrap();
                        }),
                    )?;

                    result.recv_timeout(Duration::from_secs(5))??;
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(
            saturated.to_string(),
            "Catalog worker command queue is full"
        );
        assert_eq!(batches, [vec![Data::Quote(stub_quote())]]);
        assert_eq!(
            *calls.lock().unwrap(),
            ["reset_session", "query_batch_session None"]
        );
    }

    #[rstest]
    fn test_worker_reader_allows_progress_on_a_single_runtime_worker() {
        use std::process::Command;

        use nautilus_common::live::{get_runtime, set_runtime};
        use tempfile::TempDir;

        use crate::backend::parquet::catalog::ParquetDataCatalog;

        const CHILD: &str = "NAUTILUS_CATALOG_WORKER_RUNTIME_CHILD";

        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "catalog::worker::tests::test_worker_reader_allows_progress_on_a_single_runtime_worker",
                    "--exact",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        set_runtime(runtime).unwrap();
        let directory = TempDir::new().unwrap();
        let catalog = ParquetDataCatalog::builder()
            .uri(directory.path())
            .build()
            .unwrap();
        catalog
            .write_to_parquet(&[stub_quote()], None, None, None)
            .unwrap();
        let worker = CatalogWorker::try_start_for_reads(Box::new(catalog)).unwrap();
        let (reply, result) = mpsc::channel();

        get_runtime().spawn(async move {
            let mut rows = Vec::new();
            let read = worker.try_read_batches(
                stub_query(),
                Instant::now() + Duration::from_secs(5),
                |batch| {
                    rows.extend(batch.to_data_vec_for_compat());
                    Ok(())
                },
            );

            reply.send(read.map(|()| rows)).unwrap();
        });

        let rows = result
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(rows, [Data::Quote(stub_quote())]);
    }

    #[rstest]
    fn test_close_session_drops_open_session() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        let session_id = worker.open_session(stub_query(), Some(1)).unwrap();

        let first_close = worker.close_session(session_id).unwrap();
        let second_close = worker.close_session(session_id).unwrap();

        assert!(first_close);
        assert!(!second_close);
    }

    #[rstest]
    fn test_reader_rejects_reply_buffered_after_deadline() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        let deadline = Instant::now() + Duration::from_millis(100);
        let mut replied = false;

        let result = worker.send_before(deadline, |reply| {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            reply.send(Ok(true)).unwrap();
            replied = true;

            CatalogCommand::CloseSession {
                session_id: UUID4::new(),
                reply,
            }
        });

        assert!(replied);
        assert!(result.unwrap_err().is::<CatalogReadTimeout>());
    }

    #[rstest]
    fn errored_session_is_removed_after_pull() {
        let session_id = UUID4::new();
        let mut sessions = AHashMap::new();
        sessions.insert(session_id, Box::new(FailingSession) as DataBatchQueryResult);

        let first = pull_session(&mut sessions, session_id).unwrap_err();
        let second = pull_session(&mut sessions, session_id).unwrap_err();

        assert_eq!(first.to_string(), "session decode failure");
        assert_eq!(
            second.to_string(),
            format!("Catalog session {session_id} is not open"),
        );
        assert!(sessions.is_empty());
    }

    #[rstest]
    fn test_flush_reports_every_failed_async_write_then_clears() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: true,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        for message in [
            "first write failed",
            "second write failed",
            "third write failed",
        ] {
            let params = Params::new([("test_error".to_string(), message.into())].into());
            worker
                .write_async(CatalogWriteJob {
                    data: DataBatch::Quote(vec![stub_quote()].into()),
                    start: None,
                    end: None,
                    params: Some(params),
                })
                .unwrap();
        }

        let error = worker.flush().unwrap_err();

        assert_eq!(
            error.to_string(),
            "3 asynchronous catalog writes failed: first write failed; second write failed; \
             third write failed",
        );
        assert_eq!(error.root_cause().to_string(), "first write failed");
        assert!(worker.flush().is_ok(), "flush must clear reported failures");
    }

    #[rstest]
    fn test_open_session_rejects_beyond_the_session_limit() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        let session_ids = (0..MAX_OPEN_SESSIONS)
            .map(|_| worker.open_session(stub_query(), Some(1)).unwrap())
            .collect::<Vec<_>>();

        let error = worker.open_session(stub_query(), Some(1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Catalog session limit of {MAX_OPEN_SESSIONS} reached; close finished sessions before opening more"
            ),
        );

        assert!(worker.close_session(session_ids[0]).unwrap());
        let rejected = worker
            .try_read_batches(
                stub_query(),
                Instant::now() + Duration::from_secs(5),
                |_| anyhow::bail!("Batch rejected"),
            )
            .unwrap_err();
        assert_eq!(rejected.to_string(), "Batch rejected");
        assert!(
            worker.open_session(stub_query(), Some(1)).is_ok(),
            "rejecting a batch must free the slot opened by its session",
        );
    }

    #[rstest]
    fn test_pull_session_async_invokes_callback_on_worker_thread() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        let session_id = worker.open_session(stub_query(), Some(1)).unwrap();
        let (tx, rx) = mpsc::channel();

        worker
            .pull_session_async(
                session_id,
                Box::new(move |result| {
                    let _ = tx.send((
                        thread::current().id(),
                        result.map(|batch| batch.unwrap().len()),
                    ));
                }),
            )
            .unwrap();

        let (callback_thread, result) = rx.recv_timeout(Duration::from_secs(5)).unwrap();

        assert_eq!(result.unwrap(), 1);
        assert_ne!(callback_thread, thread::current().id());
    }

    #[rstest]
    fn test_flush_returns_single_async_failure_without_context() {
        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: true,
            query_thread: Arc::new(Mutex::new(None)),
        }));

        worker
            .write_instruments_async(vec![InstrumentAny::CurrencyPair(audusd_sim())])
            .unwrap();
        let error = worker.flush().unwrap_err();

        assert_eq!(error.to_string(), "stub instrument write failure");
        assert_eq!(error.chain().count(), 1);
    }

    #[derive(Debug, Default)]
    struct RecordingCatalog {
        label: &'static str,
        calls: Arc<Mutex<Vec<String>>>,
        write_gate: Option<Receiver<()>>,
        fork: bool,
        panic_on_query: bool,
    }

    impl RecordingCatalog {
        fn record(&self, call: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{}{call}", self.label));
        }
    }

    impl CatalogReader for RecordingCatalog {
        fn fork_query_catalog(&self) -> anyhow::Result<Option<DataCatalog>> {
            if !self.fork {
                return Ok(None);
            }

            Ok(Some(Box::new(Self {
                label: "fork ",
                calls: self.calls.clone(),
                ..Self::default()
            })))
        }

        fn reset_session(&mut self) {
            self.record("reset_session");
        }

        fn instruments(
            &mut self,
            query: &CatalogInstrumentQuery,
        ) -> anyhow::Result<Vec<InstrumentAny>> {
            self.record(&format!("instruments {:?}", query.instrument_ids));
            Ok(vec![InstrumentAny::CurrencyPair(audusd_sim())])
        }

        #[expect(
            clippy::panic_in_result_fn,
            reason = "the stub simulates a catalog backend that panics mid-query"
        )]
        fn query_batch(&mut self, _query: &CatalogQuery) -> anyhow::Result<DataBatch> {
            assert!(!self.panic_on_query, "stub query panic");

            Ok(DataBatch::Quote(vec![stub_quote()].into()))
        }

        fn query_batch_session(
            &mut self,
            _query: &CatalogQuery,
            chunk_size: Option<usize>,
        ) -> anyhow::Result<DataBatchQueryResult> {
            self.record(&format!("query_batch_session {chunk_size:?}"));
            Ok(Box::new(TypedDataBatchSession::from_vec(
                vec![stub_quote()],
                chunk_size,
            )))
        }

        fn get_missing_intervals_for_request(
            &mut self,
            start: UnixNanos,
            end: UnixNanos,
            _data_type: NautilusDataType,
            identifier: Option<&str>,
        ) -> anyhow::Result<Vec<(u64, u64)>> {
            if identifier == Some("covered") {
                return Ok(Vec::new());
            }

            Ok(vec![(start.as_u64(), end.as_u64())])
        }

        fn query_last_timestamp(
            &mut self,
            data_type: NautilusDataType,
            identifier: Option<&str>,
        ) -> anyhow::Result<Option<u64>> {
            self.record(&format!("query_last_timestamp {data_type} {identifier:?}"));
            Ok(Some(42))
        }
    }

    impl CatalogWriter for RecordingCatalog {
        fn write_instruments(&mut self, instruments: &[InstrumentAny]) -> anyhow::Result<()> {
            self.record(&format!("write_instruments {}", instruments.len()));
            Ok(())
        }

        fn write_data(
            &mut self,
            data: &[Data],
            start: Option<UnixNanos>,
            end: Option<UnixNanos>,
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            if let Some(gate) = &self.write_gate {
                gate.recv()?;
            }

            self.record(&format!(
                "write_data {} {:?} {:?}",
                data.len(),
                start.map(|ts| ts.as_u64()),
                end.map(|ts| ts.as_u64()),
            ));
            Ok(())
        }

        fn write_records(
            &mut self,
            _record_type: NautilusRecordType,
            _batches: &[RecordBatch],
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn record_empty_coverage(
            &mut self,
            _data_type: NautilusDataType,
            _identifier: Option<&str>,
            _start: UnixNanos,
            _end: UnixNanos,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn quote_write_job() -> CatalogWriteJob {
        CatalogWriteJob {
            data: DataBatch::Quote(vec![stub_quote()].into()),
            start: Some(UnixNanos::from(1)),
            end: Some(UnixNanos::from(2)),
            params: None,
        }
    }

    #[rstest]
    fn test_worker_forwards_queries_and_writes_to_catalog() {
        let calls = Arc::new(Mutex::new(Vec::new()));

        let worker = CatalogWorker::start(Box::new(RecordingCatalog {
            calls: calls.clone(),
            ..RecordingCatalog::default()
        }));

        let identifiers = vec!["missing".to_string(), "covered".to_string()];

        let last_timestamp = worker
            .query_last_timestamp(NautilusDataType::QuoteTick, Some("missing".to_string()))
            .unwrap();
        let missing = worker
            .get_missing_intervals(
                UnixNanos::from(3),
                UnixNanos::from(9),
                NautilusDataType::QuoteTick,
                Some("missing".to_string()),
            )
            .unwrap();
        let missing_by_identifier = worker
            .get_missing_intervals_for_identifiers(
                UnixNanos::from(1),
                UnixNanos::from(10),
                NautilusDataType::QuoteTick,
                identifiers.clone(),
            )
            .unwrap();
        let coverage_by_identifier = worker
            .get_coverage_intervals_for_identifiers(
                UnixNanos::from(1),
                UnixNanos::from(10),
                NautilusDataType::QuoteTick,
                identifiers,
            )
            .unwrap();
        let batch = worker.query_batch(stub_query()).unwrap();
        let instruments = worker
            .query_instruments(
                CatalogInstrumentQuery::new()
                    .with_instrument_ids(Some(vec!["AUD/USD.SIM".to_string()])),
            )
            .unwrap();
        worker.write(quote_write_job()).unwrap();
        worker
            .write_instruments(vec![InstrumentAny::CurrencyPair(audusd_sim())])
            .unwrap();
        worker
            .write_instruments_async(vec![
                InstrumentAny::CurrencyPair(audusd_sim()),
                InstrumentAny::CurrencyPair(audusd_sim()),
            ])
            .unwrap();
        worker.flush().unwrap();

        assert_eq!(last_timestamp, Some(42));
        assert_eq!(missing, vec![(3, 9)]);
        assert_eq!(
            missing_by_identifier,
            AHashMap::from_iter([
                ("missing".to_string(), vec![(1, 10)]),
                ("covered".to_string(), Vec::new()),
            ]),
        );
        assert_eq!(
            coverage_by_identifier,
            AHashMap::from_iter([
                ("missing".to_string(), CoverageIntervals::default()),
                (
                    "covered".to_string(),
                    CoverageIntervals {
                        data: vec![ClosedInterval::new(1, 10).unwrap()],
                        empty: Vec::new(),
                    },
                ),
            ]),
        );
        assert_eq!(batch.len(), 1);
        assert_eq!(instruments, vec![InstrumentAny::CurrencyPair(audusd_sim())]);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                "query_last_timestamp QuoteTick Some(\"missing\")",
                "instruments Some([\"AUD/USD.SIM\"])",
                "write_data 1 Some(1) Some(2)",
                "write_instruments 1",
                "write_instruments 2",
            ],
        );
    }

    #[rstest]
    fn test_drop_waits_for_queued_async_writes() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let (release, gate) = mpsc::channel();

        let worker = CatalogWorker::start(Box::new(RecordingCatalog {
            calls: calls.clone(),
            write_gate: Some(gate),
            ..RecordingCatalog::default()
        }));

        worker.write_async(quote_write_job()).unwrap();

        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            release.send(()).unwrap();
        });

        drop(worker);

        assert_eq!(*calls.lock().unwrap(), vec!["write_data 1 Some(1) Some(2)"]);
        releaser.join().unwrap();
    }

    #[rstest]
    #[case::shared_catalog(false, &["reset_session", "query_batch_session Some(1)"])]
    #[case::forked_catalog(true, &["fork reset_session", "fork query_batch_session Some(1)"])]
    fn test_open_session_queries_forked_catalog_when_available(
        #[case] fork: bool,
        #[case] expected_calls: &[&str],
    ) {
        let calls = Arc::new(Mutex::new(Vec::new()));

        let worker = CatalogWorker::start(Box::new(RecordingCatalog {
            calls: calls.clone(),
            fork,
            ..RecordingCatalog::default()
        }));

        let session_id = worker.open_session(stub_query(), Some(1)).unwrap();
        let batch = worker.pull_session(session_id).unwrap().unwrap();

        assert_eq!(batch.len(), 1);
        assert_eq!(*calls.lock().unwrap(), expected_calls);
    }

    #[rstest]
    fn test_worker_reports_stopped_thread_after_catalog_panic() {
        let worker = CatalogWorker::start(Box::new(RecordingCatalog {
            panic_on_query: true,
            ..RecordingCatalog::default()
        }));

        let reply_error = worker.query_batch(stub_query()).unwrap_err();
        let handle = worker.handle.as_ref().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        while !handle.is_finished() {
            assert!(Instant::now() < deadline, "worker thread did not stop");
            thread::sleep(Duration::from_millis(1));
        }

        let send_error = worker.flush().unwrap_err();

        assert_eq!(
            reply_error.to_string(),
            "Catalog worker thread stopped before replying to the command",
        );
        assert_eq!(
            send_error.to_string(),
            "Catalog worker thread has stopped, so the command cannot be sent",
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn session_close_and_shutdown_wait_for_inflight_backend(#[case] shutdown: bool) {
        let query_thread = Arc::new(Mutex::new(None));

        let worker = CatalogWorker::start(Box::new(StubCatalog {
            fail: false,
            query_thread: Arc::clone(&query_thread),
        }));

        let session = worker.open_session(stub_query(), Some(1)).unwrap();
        let backend_gate = query_thread.lock().unwrap();
        let (query_tx, query_rx) = mpsc::channel();
        worker
            .query_batch_async(
                stub_query(),
                Box::new(move |result| {
                    query_tx.send(result.map(|batch| batch.len())).unwrap();
                }),
            )
            .unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        let (closed_tx, closed_rx) = mpsc::channel();

        // Close reports before the worker drops, so the drop's join cannot mask a close that
        // returns early
        let control = thread::spawn(move || {
            started_tx.send(()).unwrap();

            if shutdown {
                drop(worker);
                closed_tx.send(None).unwrap();
            } else {
                closed_tx
                    .send(Some(worker.close_session(session).unwrap()))
                    .unwrap();
            }
        });

        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let blocked = closed_rx.recv_timeout(Duration::from_millis(25));
        drop(backend_gate);
        let rows = query_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let closed = closed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        control.join().unwrap();
        assert_eq!(blocked, Err(mpsc::RecvTimeoutError::Timeout));
        assert_eq!(rows, 1);
        assert_eq!(closed, (!shutdown).then_some(true));
    }
}
