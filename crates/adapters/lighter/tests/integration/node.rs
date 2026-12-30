// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use std::{cell::RefCell, net::SocketAddr, rc::Rc, time::Duration};

use nautilus_common::{
    actor::{DataActor, DataActorConfig, DataActorCore},
    enums::Environment,
    messages::data::{DataResponse, DataResponseEnvelope},
    nautilus_actor,
    testing::wait_until_async,
};
use nautilus_core::UUID4;
use nautilus_lighter::{
    config::LighterExecutionClientConfig,
    factories::{LighterDataClientFactory, LighterExecutionClientFactory},
};
use nautilus_live::{
    builder::LiveNodeBuilder,
    config::{LiveExecutionEngineConfig, SubmissionRecoveryPolicy},
    node::{LiveNode, LiveNodeHandle},
};
use nautilus_model::identifiers::{ClientId, InstrumentId, TraderId};
use rstest::rstest;

use crate::data_client::{build_config, start_server};

#[rstest]
#[case::default_with_lighter(None, true, Ok(()))]
#[case::retain_with_lighter(Some(SubmissionRecoveryPolicy::RetainUnresolved), true, Ok(()))]
#[case::resolve_with_lighter(
    Some(SubmissionRecoveryPolicy::ResolveLocally),
    true,
    Err(
        "Execution client 'LIGHTER-EXEC' requires submission_recovery_policy=RetainUnresolved, configured ResolveLocally"
    )
)]
#[case::resolve_without_lighter(Some(SubmissionRecoveryPolicy::ResolveLocally), false, Ok(()))]
fn test_live_node_validates_lighter_submission_recovery_policy(
    #[case] policy: Option<SubmissionRecoveryPolicy>,
    #[case] with_lighter: bool,
    #[case] expected: Result<(), &str>,
) {
    let mut builder =
        LiveNodeBuilder::new(TraderId::from("TRADER-001"), Environment::Live).unwrap();

    if let Some(policy) = policy {
        builder = builder.with_exec_engine_config(
            LiveExecutionEngineConfig::builder()
                .submission_recovery_policy(policy)
                .build(),
        );
    }

    if with_lighter {
        builder = builder
            .add_exec_client(
                Some("LIGHTER-EXEC".to_string()),
                Box::new(LighterExecutionClientFactory::new()),
                Box::new(LighterExecutionClientConfig::default()),
            )
            .unwrap();
    }

    assert_eq!(
        builder.build().map(drop).map_err(|e| e.to_string()),
        expected.map_err(str::to_owned)
    );
}

#[derive(Debug)]
struct RequestActor {
    core: DataActorCore,
    instrument_ids: Vec<InstrumentId>,
    stop_on_completion: Option<LiveNodeHandle>,
    requests: Rc<RefCell<Vec<UUID4>>>,
    responses: Rc<RefCell<Vec<DataResponseEnvelope>>>,
}

nautilus_actor!(RequestActor);

impl DataActor for RequestActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let client_id = Some(ClientId::from("LIGHTER"));

        for instrument_id in self.instrument_ids.clone() {
            let id = self.request_instrument(instrument_id, None, None, client_id, None)?;
            self.requests.borrow_mut().push(id);
        }

        let requests = self.requests.borrow().clone();
        let group = self.request_group(requests, None)?;
        self.requests.borrow_mut().push(group);
        Ok(())
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "hook errors are logged, so failed assertions must panic"
    )]
    fn on_data_response(&mut self, response: &DataResponseEnvelope) -> anyhow::Result<()> {
        assert!(response.completed());
        assert!(!self.core.is_pending_request(response.correlation_id()));
        self.responses.borrow_mut().push(response.clone());

        if self.requests.borrow().last() == Some(response.correlation_id())
            && let Some(handle) = &self.stop_on_completion
        {
            handle.stop();
        }
        Ok(())
    }
}

struct RequestNode {
    node: LiveNode,
    requests: Rc<RefCell<Vec<UUID4>>>,
    responses: Rc<RefCell<Vec<DataResponseEnvelope>>>,
}

fn build_request_node(
    addr: SocketAddr,
    instrument_ids: &[&str],
    stop_on_completion: bool,
) -> RequestNode {
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_name("LighterRequests")
        .with_reconciliation(false)
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(LighterDataClientFactory::new()),
            Box::new(build_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();
    let requests = Rc::new(RefCell::new(Vec::new()));
    let responses = Rc::new(RefCell::new(Vec::new()));
    node.add_actor(RequestActor {
        core: DataActorCore::new(DataActorConfig::default()),
        instrument_ids: instrument_ids
            .iter()
            .map(|id| InstrumentId::from(*id))
            .collect(),
        stop_on_completion: stop_on_completion.then(|| node.handle()),
        requests: requests.clone(),
        responses: responses.clone(),
    })
    .unwrap();

    RequestNode {
        node,
        requests,
        responses,
    }
}

fn assert_one_response_per_request(requests: &[UUID4], responses: &[DataResponseEnvelope]) {
    let mut expected = requests.to_vec();
    let mut completed: Vec<_> = responses.iter().map(|r| *r.correlation_id()).collect();
    expected.sort_unstable_by_key(ToString::to_string);
    completed.sort_unstable_by_key(ToString::to_string);
    assert_eq!(completed, expected);
}

#[rstest]
#[tokio::test]
async fn test_failed_request_completes_actor_and_group() {
    let (addr, _state) = start_server().await;
    let mut request_node =
        build_request_node(addr, &["ETH-PERP.LIGHTER", "MISSING-PERP.LIGHTER"], true);

    tokio::time::timeout(Duration::from_secs(15), request_node.node.run())
        .await
        .expect("instrument requests and group must complete")
        .unwrap();

    let requests = request_node.requests.borrow();
    let responses = request_node.responses.borrow();
    let find = |id: &UUID4| responses.iter().find(|r| r.correlation_id() == id).unwrap();
    assert_one_response_per_request(&requests, &responses);

    let success = find(&requests[0]);
    assert!(success.failure_reason().is_none());
    assert!(matches!(
        success.response(),
        Some(DataResponse::Instrument(_))
    ));

    for id in &requests[1..] {
        let failure = find(id);
        let reason = failure.failure_reason().unwrap();
        assert!(reason.contains("MISSING-PERP.LIGHTER"), "was: {reason}");
        assert!(failure.response().is_none());
    }
}

#[rstest]
#[tokio::test]
async fn test_node_shutdown_completes_actor_request_in_flight() {
    let (addr, state) = start_server().await;
    let mut request_node = build_request_node(addr, &["ETH-PERP.LIGHTER"], false);
    let handle = request_node.node.handle();

    // Startup makes the first call to load the instruments
    state.rest_calls_ungated.send_replace(1);

    let run = tokio::time::timeout(Duration::from_secs(30), request_node.node.run());
    let stop = async {
        wait_until_async(
            || async { state.rest_paths.lock().await.len() == 2 },
            Duration::from_secs(10),
        )
        .await;
        handle.stop();
    };
    let (result, ()) = tokio::join!(run, stop);
    result.expect("node must stop").unwrap();

    let requests = request_node.requests.borrow();
    let responses = request_node.responses.borrow();
    assert_one_response_per_request(&requests, &responses);

    for response in responses.iter() {
        let reason = response.failure_reason().unwrap();
        assert!(
            reason.contains("Lighter instrument request cancelled"),
            "was: {reason}",
        );
        assert!(response.response().is_none());
    }
}
