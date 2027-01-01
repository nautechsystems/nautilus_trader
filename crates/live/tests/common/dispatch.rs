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

use std::{any::Any, cell::RefCell, rc::Rc};

use nautilus_common::{
    actor::{
        self, Actor, CallbackDispatchError,
        registry::{DetachedCallback, reserve_actor_detached},
    },
    messages::{
        DataEvent, ExecutionEvent, ExecutionReport, data::DataCommand, execution::TradingCommand,
    },
    msgbus::{self, MessagingSwitchboard, ShareableMessageHandler},
    runner::TradingCommandMessage,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    events::{OrderAcceptedBatch, order::spec::OrderAcceptedSpec},
    identifiers::{ClientOrderId, TraderId},
};
use ustr::Ustr;

pub(super) fn stub_data_event() -> DataEvent {
    use nautilus_model::instruments::{InstrumentAny, stubs::crypto_perpetual_ethusdt};

    DataEvent::Data(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()).into())
}

pub(super) fn stub_data_command() -> DataCommand {
    use nautilus_common::messages::data::{SubscribeCommand, subscribe::SubscribeInstruments};
    use nautilus_core::UUID4;
    use nautilus_model::identifiers::Venue;

    DataCommand::Subscribe(SubscribeCommand::Instruments(SubscribeInstruments::new(
        None,
        Venue::from("TEST"),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )))
}

pub(super) fn stub_exec_event() -> ExecutionEvent {
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide},
        identifiers::{AccountId, InstrumentId, TradeId, VenueOrderId},
        reports::FillReport,
        types::{Money, Price, Quantity},
    };

    ExecutionEvent::Report(ExecutionReport::Fill(Box::new(FillReport::new(
        AccountId::from("TEST-001"),
        InstrumentId::from("TEST.VENUE"),
        VenueOrderId::from("V-001"),
        TradeId::from("T-001"),
        OrderSide::Buy,
        Quantity::from("1.0"),
        Price::from("100.0"),
        Money::from("0.01 USD"),
        LiquiditySide::Maker,
        None,
        None,
        UnixNanos::default(),
        UnixNanos::default(),
        None,
    ))))
}

const TURN_ACTOR_ID: &str = "TURN-ACTOR";
const TURN_FAILURE_TOPIC: &str = "turn.failure";

#[derive(Debug)]
pub(super) struct TurnActor;

impl Actor for TurnActor {
    fn id(&self) -> Ustr {
        Ustr::from(TURN_ACTOR_ID)
    }

    fn handle(&mut self, _msg: &dyn Any) {}

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// Stands in for a queued author callback and records what it observes when delivered
struct TurnCallback {
    observe: Option<Box<dyn FnOnce() -> String>>,
    trace: Rc<RefCell<Vec<String>>>,
}

impl DetachedCallback<TurnActor> for TurnCallback {
    type Invocation = Box<dyn FnOnce() -> String>;

    fn prepare(&mut self, _actor: &mut TurnActor, _current: bool) -> Option<Self::Invocation> {
        self.observe.take()
    }

    fn invoke(&mut self, observe: Self::Invocation, _is_current: impl Fn() -> bool) {
        self.trace.borrow_mut().push(observe());
    }
}

pub(super) fn queue_turn_callback(
    trace: &Rc<RefCell<Vec<String>>>,
    observe: impl FnOnce() -> String + 'static,
) {
    reserve_actor_detached::<TurnActor, TurnCallback>(Ustr::from(TURN_ACTOR_ID), 0)
        .expect("callback admission")
        .commit(TurnCallback {
            observe: Some(Box::new(observe)),
            trace: trace.clone(),
        });
}

// Latches a callback dispatch failure from inside a subscriber
pub(super) fn latch_publication_failure() {
    msgbus::subscribe_any(
        TURN_FAILURE_TOPIC.into(),
        ShareableMessageHandler::from_any(|_: &dyn Any| panic!("simulated subscriber failure")),
        None,
    );
    let result = std::panic::catch_unwind(|| msgbus::publish_any(TURN_FAILURE_TOPIC.into(), &0));

    assert!(result.is_err());
    assert_eq!(
        actor::callback_failure(),
        Some(CallbackDispatchError::PublicationUnwound)
    );
}

pub(super) fn stub_trading_command_message() -> TradingCommandMessage {
    use nautilus_common::messages::execution::query::QueryAccount;
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::identifiers::AccountId;

    TradingCommandMessage::new(
        MessagingSwitchboard::exec_engine_execute(),
        TradingCommand::QueryAccount(QueryAccount::new(
            TraderId::from("TESTER-001"),
            None,
            AccountId::from("TEST-001"),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None, // correlation_id
            None, // causation_id
        )),
    )
}

pub(super) fn stub_accepted_batch_event() -> ExecutionEvent {
    ExecutionEvent::OrderAcceptedBatch(OrderAcceptedBatch::new(vec![
        OrderAcceptedSpec::builder()
            .client_order_id(ClientOrderId::from("O-017"))
            .build(),
        OrderAcceptedSpec::builder()
            .client_order_id(ClientOrderId::from("O-023"))
            .build(),
    ]))
}
