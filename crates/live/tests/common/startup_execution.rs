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

use std::{any::Any, cell::RefCell, rc::Rc, time::Duration};

use nautilus_common::{
    cache::CacheView,
    clients::ExecutionClient,
    clock::Clock,
    factories::{ClientConfig, ExecutionClientFactory},
    live::runner::{get_exec_event_sender, get_system_event_sender},
    messages::{
        ExecutionEvent, ExecutionReport, SystemEvent,
        execution::{
            GenerateFillReports, GenerateOrderStatusReports, GeneratePositionStatusReports,
        },
        system::{SocketState, SocketStateChange},
    },
    msgbus::{self, MessagingSwitchboard, TypedIntoHandler},
};
use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    accounts::AccountAny,
    enums::OmsType,
    events::{OrderEventAny, order::spec::OrderSubmittedSpec},
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, TraderId, Venue},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, MarginBalance},
};
use ustr::Ustr;

use super::{
    LiveNode, LiveNodeBuilder, LiveNodeConfig, NodeRunMode,
    dispatch_fixtures::{stub_accepted_batch_event, stub_exec_event},
};

#[derive(Debug)]
struct StartupExecutionClient {
    connected: bool,
    gate: tokio::sync::oneshot::Receiver<()>,
    trace: Rc<RefCell<Vec<String>>>,
}

#[derive(Debug)]
struct StartupExecutionFactory(RefCell<Option<StartupExecutionClient>>);

#[derive(Debug)]
struct StartupExecutionConfig;

impl ClientConfig for StartupExecutionConfig {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl ExecutionClientFactory for StartupExecutionFactory {
    fn create(
        &self,
        _: TraderId,
        _: &str,
        _: &dyn ClientConfig,
        _: CacheView,
        _: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn ExecutionClient>> {
        Ok(Box::new(self.0.take().unwrap()))
    }

    fn name(&self) -> &'static str {
        "TEST"
    }

    fn config_type(&self) -> &'static str {
        stringify!(StartupExecutionConfig)
    }
}

#[async_trait::async_trait(?Send)]
impl ExecutionClient for StartupExecutionClient {
    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn connect(&mut self) -> anyhow::Result<()> {
        let sender = get_exec_event_sender();
        let submitted = OrderSubmittedSpec::builder()
            .client_order_id(ClientOrderId::from("O-001"))
            .build();
        sender.send(ExecutionEvent::Order(OrderEventAny::Submitted(submitted)))?;
        (&mut self.gate).await?;
        sender.send(stub_exec_event())?;
        sender.send(stub_accepted_batch_event())?;
        self.connected = true;
        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.connected = false;
        get_system_event_sender().send(SystemEvent::SocketState(SocketStateChange::new(
            self.client_id(),
            Some(self.venue()),
            Ustr::from("execution"),
            SocketState::Disconnected,
        )))?;
        Ok(())
    }

    fn client_id(&self) -> ClientId {
        ClientId::from("TEST")
    }

    fn account_id(&self) -> AccountId {
        AccountId::from("TEST-001")
    }

    fn venue(&self) -> Venue {
        Venue::from("VENUE")
    }

    fn oms_type(&self) -> OmsType {
        OmsType::Netting
    }

    fn get_account(&self) -> Option<AccountAny> {
        None
    }

    fn generate_account_state(
        &self,
        _: Vec<AccountBalance>,
        _: Vec<MarginBalance>,
        _: bool,
        _: UnixNanos,
        _: Option<Params>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn start(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn generate_order_status_reports(
        &self,
        _: &GenerateOrderStatusReports,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.trace.borrow_mut().push("query".to_string());
        Ok(Vec::new())
    }

    async fn generate_position_status_reports(
        &self,
        _: &GeneratePositionStatusReports,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        Ok(Vec::new())
    }

    async fn generate_startup_mass_status(
        &self,
        lookback_mins: Option<u64>,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<Option<ExecutionMassStatus>> {
        self.trace
            .borrow_mut()
            .extend(instrument_ids.iter().map(ToString::to_string));
        self.generate_mass_status(lookback_mins).await
    }

    async fn generate_fill_reports(
        &self,
        _: GenerateFillReports,
    ) -> anyhow::Result<Vec<FillReport>> {
        Ok(Vec::new())
    }
}

pub(super) fn startup_node_with_gated_client(
    config: LiveNodeConfig,
    gate: tokio::sync::oneshot::Receiver<()>,
) -> (LiveNode, Rc<RefCell<Vec<String>>>) {
    let trace = Rc::new(RefCell::new(Vec::new()));

    let client = StartupExecutionClient {
        gate,
        connected: false,
        trace: trace.clone(),
    };

    let factory = StartupExecutionFactory(RefCell::new(Some(client)));
    let node = LiveNodeBuilder::from_config(config)
        .unwrap()
        .with_name("StartupExecution")
        .with_delay_post_stop_secs(0)
        .add_exec_client(None, Box::new(factory), Box::new(StartupExecutionConfig))
        .unwrap()
        .build()
        .unwrap();
    (node, trace)
}

pub(super) fn startup_execution_node(
    config: LiveNodeConfig,
    gate: tokio::sync::oneshot::Receiver<()>,
) -> (LiveNode, Rc<RefCell<Vec<String>>>) {
    let (node, trace) = startup_node_with_gated_client(config, gate);
    let orders = trace.clone();
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        TypedIntoHandler::from(move |event: OrderEventAny| {
            orders.borrow_mut().push(format!(
                "{:?} {}",
                event.event_type(),
                event.client_order_id()
            ));
        }),
    );

    let reports = trace.clone();
    msgbus::register_execution_report_endpoint(
        MessagingSwitchboard::exec_engine_reconcile_execution_report(),
        TypedIntoHandler::from(move |_: ExecutionReport| {
            reports.borrow_mut().push("report".to_string());
        }),
    );

    (node, trace)
}

pub(super) async fn run_until_started(node: &mut LiveNode, mode: NodeRunMode) {
    let handle = node.handle();
    let stop = async {
        while !handle.is_running() {
            tokio::task::yield_now().await;
        }

        handle.stop();
        Ok(())
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(node.run_with_mode(mode), stop)
    })
    .await
    .unwrap()
    .unwrap();
}
