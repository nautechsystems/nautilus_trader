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

use std::{cell::Cell, collections::VecDeque, rc::Rc};

use nautilus_model::{
    data::{Data, DataBatch, QuoteTick},
    identifiers::InstrumentId,
    types::{Price, Quantity},
};
#[cfg(feature = "defi")]
use nautilus_model::{
    defi::{
        DefiData,
        data::block::BlockPosition,
        pool_analysis::snapshot::{PoolAnalytics, PoolSnapshot, PoolState},
    },
    identifiers::{Symbol, Venue},
};

use super::{ReplayBatch, ReplayKey, ReplayPoll, ReplaySource};

pub(super) fn ready<T>(poll: anyhow::Result<ReplayPoll<T>>) -> T {
    match poll.unwrap() {
        ReplayPoll::Ready(data) => data,
        _ => panic!("expected ready replay data"),
    }
}

#[derive(Clone)]
pub(super) enum Step {
    Batch(Vec<u64>),
    Pending(Option<ReplayKey>),
    Complete,
    Fail,
}

pub(super) struct ScriptSource {
    steps: VecDeque<Step>,
    original: Vec<Step>,
    pub(super) polls: Rc<Cell<usize>>,
    pub(super) reset_fails: Rc<Cell<bool>>,
}

impl ScriptSource {
    pub(super) fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: steps.clone().into(),
            original: steps,
            polls: Rc::new(Cell::new(0)),
            reset_fails: Rc::new(Cell::new(false)),
        }
    }
}

impl ReplaySource for ScriptSource {
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
        self.polls.set(self.polls.get() + 1);

        match self.steps.pop_front().expect("unexpected source poll") {
            Step::Batch(times) => {
                if times.is_empty() {
                    return Ok(ReplayPoll::Ready(ReplayBatch::Compatibility(
                        Vec::new().into(),
                    )));
                }

                let quotes: Vec<QuoteTick> = times
                    .into_iter()
                    .map(|ts| quote_tick("SOURCE.SIM", ts))
                    .collect();
                Ok(ReplayPoll::Ready(ReplayBatch::Typed(DataBatch::from(
                    quotes,
                ))))
            }
            Step::Pending(frontier) => Ok(ReplayPoll::Pending { frontier }),
            Step::Complete => Ok(ReplayPoll::Complete),
            Step::Fail => anyhow::bail!("scripted source failure"),
        }
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.reset_fails.get(), "scripted reset failure");
        self.steps = self.original.clone().into();
        Ok(())
    }
}

pub(super) fn quote_tick(id: &str, ts: u64) -> QuoteTick {
    QuoteTick::new(
        InstrumentId::from(id),
        Price::from("1.0"),
        Price::from("1.0"),
        Quantity::from(100),
        Quantity::from(100),
        ts.into(),
        ts.into(),
    )
}

pub(super) fn quote(id: &str, ts: u64) -> Data {
    Data::Quote(quote_tick(id, ts))
}

#[cfg(feature = "defi")]
pub(super) fn defi_pool_snapshot(
    ts_event: u64,
    ts_init: u64,
    block: u64,
    tx_hash: &str,
    transaction_index: u32,
    log_index: u32,
) -> DefiData {
    let instrument_id = InstrumentId::new(Symbol::from("ETH/USDC"), Venue::from("UNISWAPV3"));

    let snapshot = PoolSnapshot::new(
        instrument_id,
        PoolState::default(),
        Vec::new(),
        Vec::new(),
        PoolAnalytics::default(),
        BlockPosition::new(block, tx_hash.to_string(), transaction_index, log_index),
        ts_event.into(),
        ts_init.into(),
    );

    DefiData::PoolSnapshot(snapshot)
}

#[cfg(feature = "defi")]
pub(super) fn defi_snapshot(
    ts_event: u64,
    ts_init: u64,
    block: u64,
    tx_hash: &str,
    transaction_index: u32,
    log_index: u32,
) -> Data {
    Data::Defi(Box::new(defi_pool_snapshot(
        ts_event,
        ts_init,
        block,
        tx_hash,
        transaction_index,
        log_index,
    )))
}
