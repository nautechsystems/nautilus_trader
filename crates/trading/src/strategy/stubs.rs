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

//! Test support for strategies under queued callback delivery.

use std::fmt::Debug;

use nautilus_common::{
    actor::{DataActorNative, QueuedCallbackScope, data_actor::deliver},
    component::{Component, register_component_actor},
    enums::ComponentTrigger,
    msgbus::{self, TypedHandler, switchboard::get_event_order_topic},
};
use nautilus_model::events::OrderEventAny;
use ustr::Ustr;

use super::{Strategy, StrategyNative};

// Runs a registered strategy without its start hook and routes its order events as the trader does
pub(crate) fn run_with_queued_order_events<T>(mut strategy: T) -> (Ustr, QueuedCallbackScope)
where
    T: Strategy + StrategyNative + DataActorNative + Component + Debug + 'static,
{
    strategy.initialize().unwrap();
    strategy.transition_state(ComponentTrigger::Start).unwrap();
    strategy
        .transition_state(ComponentTrigger::StartCompleted)
        .unwrap();
    let strategy_id = strategy.strategy_id().unwrap();
    let actor_id = strategy_id.inner();
    register_component_actor(strategy);

    let handler = TypedHandler::from(move |event: &OrderEventAny| {
        let delivered = deliver(
            actor_id,
            event,
            |strategy: &mut T, event: &OrderEventAny| {
                strategy.handle_order_event(event.clone());
            },
        );

        assert!(delivered, "Strategy {actor_id} not found");
    });

    let topic = get_event_order_topic(strategy_id);
    msgbus::subscribe_order_events(topic.into(), handler, None);
    (actor_id, QueuedCallbackScope::enter())
}
