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

use nautilus_common::{cache::Cache, messages::ExecutionReport, msgbus::TypedIntoHandler};
use nautilus_execution::engine::SnapshotAnchorer;
use nautilus_system::{KernelEventStore, RegisteredComponents, event_store::EventStoreConfig};

use super::*;
use crate::dispatch_fixtures::stub_exec_event;

#[derive(Debug)]
struct ReplayKernelEventStore {
    fail_restore: bool,
}

impl KernelEventStore for ReplayKernelEventStore {
    fn restore_parent_cache(
        &mut self,
        _instance_id: UUID4,
        _cache: &mut Cache,
    ) -> anyhow::Result<()> {
        if self.fail_restore {
            anyhow::bail!("replay restore failed");
        }

        Ok(())
    }

    fn open(
        &mut self,
        _instance_id: UUID4,
        _components: &RegisteredComponents,
        _environment: Environment,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn snapshot_anchorer(&self) -> Option<SnapshotAnchorer> {
        None
    }

    fn seal(&mut self, _ts_init: UnixNanos) {}

    fn run_id(&self) -> Option<&str> {
        Some("replay-child")
    }

    fn parent_run_id(&self) -> Option<&str> {
        Some("seed-run")
    }

    fn is_event_store_replay_configured(&self) -> bool {
        true
    }

    fn is_halted(&self) -> bool {
        false
    }
}

fn live_node_with_replay_store(fail_restore: bool) -> LiveNode {
    // load_state must be true: the kernel rejects event-store replay otherwise,
    // and LiveNodeConfig defaults it to false.
    let builder = LiveNodeBuilder::new(TraderId::default(), Environment::Live)
        .unwrap()
        .with_exec_engine_config(LiveExecutionEngineConfig {
            reconciliation: false,
            ..Default::default()
        })
        .with_load_state(true)
        .with_name("TestKernel")
        .with_event_store(move |_instance_id: UUID4, _clock: Rc<RefCell<dyn Clock>>| {
            Ok(Box::new(ReplayKernelEventStore { fail_restore }) as Box<dyn KernelEventStore>)
        });

    builder.build().unwrap()
}

#[rstest]
#[tokio::test]
async fn test_event_store_replay_startup(
    #[values(false, true)] integrated: bool,
    #[values(false, true)] fail_restore: bool,
) {
    let mut node = live_node_with_replay_store(fail_restore);
    let handle = node.handle();
    let sender = get_exec_event_sender();
    assert!(!sender.is_closed());

    if integrated {
        node.run().await.unwrap();
    } else {
        node.start().await.unwrap();
    }

    let expected = if fail_restore {
        NodeState::Stopped
    } else {
        NodeState::Running
    };

    assert_eq!(handle.state(), expected);
    assert_eq!(handle.is_running(), !fail_restore);
    assert!(node.kernel().is_event_store_replay_configured());
    assert_eq!(node.kernel().is_event_store_replay(), !fail_restore);
    assert_eq!(sender.is_closed(), integrated);
}

#[rstest]
#[case::standalone(false)]
#[case::integrated(true)]
#[tokio::test]
async fn test_event_store_replay_preserves_stop_request(#[case] integrated: bool) {
    let mut node = live_node_with_replay_store(false);
    msgbus::register_execution_report_endpoint(
        MessagingSwitchboard::exec_engine_reconcile_execution_report(),
        TypedIntoHandler::from(|_: ExecutionReport| panic!("Live report dispatched during replay")),
    );

    let sender = get_exec_event_sender();
    sender.send(stub_exec_event()).unwrap();
    let handle = node.handle();
    handle.stop();

    if integrated {
        node.run().await.unwrap();
    } else {
        node.start().await.unwrap();
    }

    assert_eq!(handle.state(), NodeState::Stopped);
    assert!(handle.should_stop());
    assert!(node.kernel().is_event_store_replay());
    assert_eq!(sender.is_closed(), integrated);
}

#[cfg(all(unix, not(madsim)))]
#[tokio::test]
async fn test_run_event_store_replay_leaves_process_signal_disposition() {
    use std::{os::unix::process::ExitStatusExt, process::Command};

    const REPLAY_CHILD: &str = "NAUTILUS_LIVE_REPLAY_SIGNAL_CHILD";

    if std::env::var_os(REPLAY_CHILD).is_some() {
        let mut node = live_node_with_replay_store(false);
        node.run().await.unwrap();
        assert_eq!(node.state(), NodeState::Running);
        assert!(node.kernel().is_event_store_replay());

        let status = Command::new("kill")
            .args(["-s", "TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        std::future::pending::<()>().await;
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "node::serial_tests::replay::test_run_event_store_replay_leaves_process_signal_disposition",
        ])
        .env(REPLAY_CHILD, "1")
        .spawn()
        .unwrap();

    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;

    if status.is_err() {
        let _ = child.kill();
        child.wait().unwrap();
    }

    assert_eq!(
        status
            .expect("replay child did not exit after SIGTERM")
            .signal(),
        Some(15)
    );
}

#[rstest]
fn test_build_rejects_event_store_config_without_factory(#[values(false, true)] builder: bool) {
    let config = LiveNodeConfig {
        event_store: Some(EventStoreConfig::default()),
        ..Default::default()
    };

    let result = if builder {
        LiveNodeBuilder::from_config(config).unwrap().build()
    } else {
        LiveNode::build("TestNode".to_string(), Some(config))
    };

    assert!(result.unwrap_err().to_string().contains("with_event_store"));
}
