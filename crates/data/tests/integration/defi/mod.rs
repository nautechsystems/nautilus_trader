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

//! Integration tests for DeFi client subscriptions, engine processing, and pool profiling.

mod bootstrap;
mod client;
mod events;
mod lifecycle;
mod subscriptions;

use std::{cell::RefCell, rc::Rc, sync::Arc};

use alloy_primitives::U256;
use nautilus_common::{
    actor::{DataActor, DataActorCore, data_actor::DataActorConfig},
    cache::Cache,
    clock::{Clock, VirtualClock},
    component::Component,
    messages::{
        data::DataCommand,
        defi::{
            DefiRequestCommand, DefiSubscribeCommand, DefiUnsubscribeCommand, PoolSnapshotResponse,
        },
    },
    msgbus::{self, MessageBus, TypedIntoHandler, switchboard::MessagingSwitchboard},
    nautilus_actor,
    runner::{SyncDataCommandSender, set_data_cmd_sender},
};
use nautilus_core::UUID4;
use nautilus_data::{
    client::DataClientAdapter,
    engine::{DataEngine, config::DataEngineConfig},
};
use nautilus_model::{
    defi::{
        DefiData, Pool, PoolProfiler, PoolSwap, data::DexPoolData, pool_analysis::PoolSnapshot,
    },
    identifiers::{ActorId, ClientId, InstrumentId, TraderId},
};

use crate::common::{defi::make_initialized_pool_and_swap, mocks::MockDataClient};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PoolShape {
    Pool,
    Swaps,
    LiquidityUpdates,
    FeeCollects,
    FlashEvents,
}

impl PoolShape {
    fn from_subscribe(command: &DefiSubscribeCommand) -> Option<Self> {
        match command {
            DefiSubscribeCommand::Pool(_) => Some(Self::Pool),
            DefiSubscribeCommand::PoolSwaps(_) => Some(Self::Swaps),
            DefiSubscribeCommand::PoolLiquidityUpdates(_) => Some(Self::LiquidityUpdates),
            DefiSubscribeCommand::PoolFeeCollects(_) => Some(Self::FeeCollects),
            DefiSubscribeCommand::PoolFlashEvents(_) => Some(Self::FlashEvents),
            DefiSubscribeCommand::Blocks(_) => None,
        }
    }

    fn from_unsubscribe(command: &DefiUnsubscribeCommand) -> Option<Self> {
        match command {
            DefiUnsubscribeCommand::Pool(_) => Some(Self::Pool),
            DefiUnsubscribeCommand::PoolSwaps(_) => Some(Self::Swaps),
            DefiUnsubscribeCommand::PoolLiquidityUpdates(_) => Some(Self::LiquidityUpdates),
            DefiUnsubscribeCommand::PoolFeeCollects(_) => Some(Self::FeeCollects),
            DefiUnsubscribeCommand::PoolFlashEvents(_) => Some(Self::FlashEvents),
            DefiUnsubscribeCommand::Blocks(_) => None,
        }
    }
}

#[derive(Debug)]
struct DefiActor {
    core: DataActorCore,
}

nautilus_actor!(DefiActor);

impl DataActor for DefiActor {}

struct DefiFixture {
    _bus: Rc<RefCell<MessageBus>>,
    actors: Vec<DefiActor>,
    engine: Rc<RefCell<DataEngine>>,
    client_ids: Vec<ClientId>,
    recorders: Vec<Rc<RefCell<Vec<DataCommand>>>>,
    pool: Pool,
    swap: PoolSwap,
}

impl DefiFixture {
    fn new(pool_cached: bool) -> Self {
        Self::with_config(pool_cached, None)
    }

    fn with_config(pool_cached: bool, config: Option<DataEngineConfig>) -> Self {
        let trader_id = TraderId::from("TRADER-001");
        let bus = MessageBus::new(trader_id, UUID4::new(), None, None).register_message_bus();
        set_data_cmd_sender(Arc::new(SyncDataCommandSender));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let engine = Rc::new(RefCell::new(DataEngine::new(
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            Rc::clone(&cache),
            config,
        )));

        let target = Rc::clone(&engine);
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_queue_execute(),
            TypedIntoHandler::from(move |command: DataCommand| {
                target.borrow_mut().execute(command);
            }),
        );

        let client_ids = vec![ClientId::from("DEFI-A"), ClientId::from("DEFI-B")];

        let recorders: Vec<_> = client_ids
            .iter()
            .map(|client_id| {
                let recorder = Rc::new(RefCell::new(Vec::new()));
                let client = MockDataClient::new_with_recorder(
                    Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
                    Rc::clone(&cache),
                    *client_id,
                    None,
                    Some(Rc::clone(&recorder)),
                );
                let adapter =
                    DataClientAdapter::new(*client_id, None, false, false, Box::new(client));
                engine.borrow_mut().register_client(adapter, None);
                recorder
            })
            .collect();

        let actors = (0..2)
            .map(|index| {
                let mut actor = DefiActor {
                    core: DataActorCore::new(DataActorConfig {
                        actor_id: Some(ActorId::from(format!("DEFI-SUBSCRIBER-{index}"))),
                        ..Default::default()
                    }),
                };

                actor
                    .register(
                        trader_id,
                        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
                        Rc::clone(&cache),
                    )
                    .unwrap();
                actor
            })
            .collect();

        let (pool, swap) = make_initialized_pool_and_swap();
        if pool_cached {
            cache.borrow_mut().add_pool(pool.clone()).unwrap();
        }

        Self {
            _bus: bus,
            actors,
            engine,
            client_ids,
            recorders,
            pool,
            swap,
        }
    }

    fn instrument_id(&self) -> InstrumentId {
        self.pool.instrument_id
    }

    fn subscribe(&mut self, actor: usize, shape: PoolShape, client_id: ClientId) {
        let instrument_id = self.instrument_id();
        let actor = &mut self.actors[actor];
        let client_id = Some(client_id);
        match shape {
            PoolShape::Pool => actor.subscribe_pool(instrument_id, client_id, None),
            PoolShape::Swaps => actor.subscribe_pool_swaps(instrument_id, client_id, None),
            PoolShape::LiquidityUpdates => {
                actor.subscribe_pool_liquidity_updates(instrument_id, client_id, None);
            }
            PoolShape::FeeCollects => {
                actor.subscribe_pool_fee_collects(instrument_id, client_id, None);
            }
            PoolShape::FlashEvents => {
                actor.subscribe_pool_flash_events(instrument_id, client_id, None);
            }
        }
    }

    fn unsubscribe(&mut self, actor: usize, shape: PoolShape, client_id: ClientId) {
        let instrument_id = self.instrument_id();
        let actor = &mut self.actors[actor];
        let client_id = Some(client_id);
        match shape {
            PoolShape::Pool => actor.unsubscribe_pool(instrument_id, client_id, None),
            PoolShape::Swaps => actor.unsubscribe_pool_swaps(instrument_id, client_id, None),
            PoolShape::LiquidityUpdates => {
                actor.unsubscribe_pool_liquidity_updates(instrument_id, client_id, None);
            }
            PoolShape::FeeCollects => {
                actor.unsubscribe_pool_fee_collects(instrument_id, client_id, None);
            }
            PoolShape::FlashEvents => {
                actor.unsubscribe_pool_flash_events(instrument_id, client_id, None);
            }
        }
    }

    fn subscribes(&self, client: usize) -> Vec<PoolShape> {
        self.recorders[client]
            .borrow()
            .iter()
            .filter_map(|command| match command {
                DataCommand::DefiSubscribe(command) => PoolShape::from_subscribe(command),
                _ => None,
            })
            .collect()
    }

    fn unsubscribes(&self, client: usize) -> Vec<PoolShape> {
        self.recorders[client]
            .borrow()
            .iter()
            .filter_map(|command| match command {
                DataCommand::DefiUnsubscribe(command) => PoolShape::from_unsubscribe(command),
                _ => None,
            })
            .collect()
    }

    fn snapshot_requests(&self, client: usize) -> Vec<UUID4> {
        self.recorders[client]
            .borrow()
            .iter()
            .filter_map(|command| match command {
                DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(request)) => {
                    Some(request.request_id)
                }
                _ => None,
            })
            .collect()
    }

    fn has_profiler(&self) -> bool {
        self.engine
            .borrow()
            .cache()
            .borrow()
            .pool_profiler(&self.instrument_id())
            .is_some()
    }

    fn profiler_total_swaps(&self) -> Option<u64> {
        self.engine
            .borrow()
            .cache()
            .borrow()
            .pool_profiler(&self.instrument_id())
            .map(|profiler| profiler.analytics.total_swaps)
    }

    fn profiler_last_block(&self) -> Option<u64> {
        self.engine
            .borrow()
            .cache()
            .borrow()
            .pool_profiler(&self.instrument_id())
            .and_then(|profiler| profiler.last_processed_event.as_ref())
            .map(|position| position.number)
    }

    fn profiler_last_position(&self) -> Option<(u64, u32, u32)> {
        self.engine
            .borrow()
            .cache()
            .borrow()
            .pool_profiler(&self.instrument_id())
            .and_then(|profiler| profiler.last_processed_event.as_ref())
            .map(|position| {
                (
                    position.number,
                    position.transaction_index,
                    position.log_index,
                )
            })
    }

    fn profiler_fee_protocol(&self) -> Option<u8> {
        self.engine
            .borrow()
            .cache()
            .borrow()
            .pool_profiler(&self.instrument_id())
            .map(|profiler| profiler.state.fee_protocol)
    }

    fn profiler_protocol_fees(&self) -> Option<(U256, U256)> {
        self.engine
            .borrow()
            .cache()
            .borrow()
            .pool_profiler(&self.instrument_id())
            .map(|profiler| {
                (
                    profiler.state.protocol_fees_token0,
                    profiler.state.protocol_fees_token1,
                )
            })
    }

    /// Builds a usable snapshot positioned at the fixture swap.
    fn snapshot(&self) -> PoolSnapshot {
        let mut profiler = PoolProfiler::new(Arc::new(self.pool.clone()));
        profiler
            .initialize(self.pool.initial_sqrt_price_x96.unwrap())
            .unwrap();
        profiler
            .process(&DexPoolData::Swap(self.swap.clone()))
            .unwrap();
        profiler.extract_snapshot().unwrap()
    }

    fn respond(&self, correlation_id: UUID4, snapshot: PoolSnapshot) {
        let response = PoolSnapshotResponse::new(correlation_id, snapshot);
        self.engine.borrow_mut().process(&response);
    }

    #[expect(clippy::await_holding_refcell_ref)] // Single-threaded test
    async fn try_disconnect(&self) -> anyhow::Result<()> {
        self.engine.borrow_mut().disconnect().await
    }

    async fn disconnect(&self) {
        self.try_disconnect().await.unwrap();
    }

    /// Answers the first snapshot request after the pool arrives, then subscribes a second
    /// actor, which builds its profiler from the cached pool. Returns whether the answer
    /// installed a profiler.
    fn answer_first_request_then_resubscribe(&mut self) -> bool {
        let snapshot = self.snapshot();
        self.engine
            .borrow_mut()
            .process_defi_data(DefiData::Pool(self.pool.clone()));

        self.respond(self.snapshot_requests(0)[0], snapshot);
        let installed_by_answer = self.has_profiler();
        self.subscribe(1, PoolShape::Swaps, self.client_ids[0]);
        installed_by_answer
    }

    /// Publishes a swap after every previously applied event and reports whether the
    /// engine's pool updater applied it to the cached profiler.
    fn updater_applies_swap(&mut self) -> bool {
        let block = self.swap.block + 1;
        self.publish_swap_at(block);
        self.profiler_last_block() == Some(block)
    }

    fn publish_swap_at(&mut self, block: u64) {
        self.publish_swap_at_position(block, 0, 0);
    }

    fn publish_swap_at_position(&mut self, block: u64, tx_index: u32, log_index: u32) {
        self.swap.block = self.swap.block.max(block);
        let mut swap = self.swap.clone();
        swap.block = block;
        swap.transaction_index = tx_index;
        swap.log_index = log_index;
        self.engine
            .borrow_mut()
            .process_defi_data(DefiData::PoolSwap(swap));
    }
}
