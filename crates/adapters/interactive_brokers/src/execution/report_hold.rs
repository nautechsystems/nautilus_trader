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

//! Execution reports held until the core cache has their instrument.

use std::{collections::VecDeque, sync::Arc};

use ahash::{AHashMap, AHashSet};
use nautilus_common::{
    live::sender::EventSender,
    messages::{DataEvent, ExecutionEvent, data::DataResponseEnvelope, execution::ExecutionReport},
    msgbus::{self, TypedHandler, switchboard::MessagingSwitchboard},
};
use nautilus_core::UUID4;
use nautilus_live::ExecutionClientCore;
use nautilus_model::identifiers::InstrumentId;
use parking_lot::Mutex;

use super::core::ExecutionSession;
use crate::providers::instruments::InteractiveBrokersInstrumentProvider;

/// Sends the execution reports of a client, holding those of an instrument the core cache does not
/// have: the live runner takes execution events ahead of data events, so the engine would drop a
/// report that follows the publication of its instrument.
///
/// A hold ends when the data engine has taken everything queued for it, so it needs no timeout.
#[derive(Clone, Default)]
pub(super) struct ReportHold {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    // Where a confirmation is requested and the ID of its handler, unset where no data engine
    // can answer one
    confirmation: Option<(EventSender<DataEvent>, UUID4)>,
    // Instruments the core cache is known to have
    cached: AHashSet<InstrumentId>,
    held: AHashMap<InstrumentId, HeldReports>,
    // The instrument of each unanswered confirmation, oldest first
    requested: VecDeque<InstrumentId>,
}

// The reports of one instrument in arrival order
struct HeldReports {
    sender: EventSender<ExecutionEvent>,
    reports: Vec<ExecutionReport>,
}

impl ReportHold {
    // Runs on the node thread, which owns the message bus and the cache, as do `stop` and
    // `confirm`
    pub(super) fn start(&self, core: &ExecutionClientCore, data_sender: EventSender<DataEvent>) {
        if !msgbus::get_message_bus()
            .borrow()
            .is_registered(MessagingSwitchboard::data_engine_process())
        {
            return;
        }
        let cached = core
            .cache()
            .instrument_ids(None)
            .into_iter()
            .copied()
            .collect();
        let mut state = self.state.lock();
        state.cached = cached;

        // A reconnect keeps the handler, which the confirmations still queued name
        if state.confirmation.is_none() {
            let id = UUID4::new();
            state.confirmation = Some((data_sender, id));
            self.register_handler(core.clone(), id);
        }
    }

    pub(super) fn stop(&self) {
        let mut state = self.state.lock();

        if let Some((_, id)) = state.confirmation.take() {
            msgbus::get_message_bus()
                .borrow_mut()
                .take_response_handler(&id);
        }
        state.requested.clear();

        for (instrument_id, held) in state.held.drain() {
            log::warn!(
                "Passing on {} IB execution reports of {instrument_id} on stop, before the cache has it",
                held.reports.len()
            );
            held.release(instrument_id);
        }
    }

    // Records that the cache has the instrument, and releases the reports held for it
    pub(super) fn instrument_cached(&self, instrument_id: InstrumentId) {
        let mut state = self.state.lock();
        state.cached.insert(instrument_id);

        // Released under the lock, so a later report cannot overtake them
        if let Some(held) = state.held.remove(&instrument_id) {
            held.release(instrument_id);
        }
    }

    fn send(
        &self,
        sender: &EventSender<ExecutionEvent>,
        provider: &InteractiveBrokersInstrumentProvider,
        report: ExecutionReport,
    ) -> anyhow::Result<()> {
        let instrument_id = match &report {
            ExecutionReport::Order(order) | ExecutionReport::OrderWithFills(order, _) => {
                Some(order.instrument_id)
            }
            ExecutionReport::Fill(fill) => Some(fill.instrument_id),
            ExecutionReport::Position(_) | ExecutionReport::MassStatus(_) => None,
        };
        let mut state = self.state.lock();

        if let Some(instrument_id) = instrument_id {
            if let Some(held) = state.held.get_mut(&instrument_id) {
                held.reports.push(report);
                return Ok(());
            }

            if !state.cached.contains(&instrument_id)
                && state.request_confirmation(instrument_id, provider)
            {
                log::debug!("Holding IB execution reports until the cache has {instrument_id}");
                let held = HeldReports {
                    sender: sender.clone(),
                    reports: vec![report],
                };
                state.held.insert(instrument_id, held);
                return Ok(());
            }
        }
        sender.send(ExecutionEvent::Report(report))?;
        Ok(())
    }

    fn register_handler(&self, core: ExecutionClientCore, id: UUID4) {
        let hold = self.clone();
        let handler = TypedHandler::from(move |_: &DataResponseEnvelope| {
            hold.confirm(&core);
            hold.register_handler(core.clone(), id);
        });

        msgbus::register_response_handler(&id, handler);
    }

    // Answers the oldest confirmation. The data engine has taken the instrument's publication,
    // queued ahead of it, so an instrument still missing was rejected by the cache or never
    // published
    fn confirm(&self, core: &ExecutionClientCore) {
        let Some(instrument_id) = self.state.lock().requested.pop_front() else {
            return;
        };

        if core.cache().instrument(&instrument_id).is_some() {
            self.instrument_cached(instrument_id);
            return;
        }
        let mut state = self.state.lock();

        if let Some(held) = state.held.remove(&instrument_id) {
            log::error!(
                "IB instrument {instrument_id} did not reach the cache, so the engine cannot apply {} execution reports of it: they need reconciliation",
                held.reports.len()
            );
            held.release(instrument_id);
        }
    }
}

impl State {
    // Publishes the provider's definition, as nothing may have published it, then asks the data
    // engine to answer once it has taken it. Returns whether an answer will come
    fn request_confirmation(
        &mut self,
        instrument_id: InstrumentId,
        provider: &InteractiveBrokersInstrumentProvider,
    ) -> bool {
        let Some((data_sender, id)) = &self.confirmation else {
            return false;
        };
        let definition = provider
            .find(&instrument_id)
            .map(|instrument| DataEvent::Data(instrument.into()));
        let answer = DataEvent::ResponseEnvelope(DataResponseEnvelope::terminal(*id, None));

        for event in definition.into_iter().chain(std::iter::once(answer)) {
            if let Err(e) = data_sender.send(event) {
                log::warn!("Failed to request IB instrument {instrument_id} in the cache: {e}");
                return false;
            }
        }
        self.requested.push_back(instrument_id);
        true
    }
}

impl HeldReports {
    fn release(self, instrument_id: InstrumentId) {
        for report in self.reports {
            if let Err(e) = self.sender.send(ExecutionEvent::Report(report)) {
                log::error!("Failed to send an IB execution report of {instrument_id}: {e}");
            }
        }
    }
}

impl ExecutionSession {
    pub(super) fn send_report(&self, report: ExecutionReport) -> anyhow::Result<()> {
        self.report_hold
            .send(&self.exec_sender, &self.instrument_provider, report)
    }
}
