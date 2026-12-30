# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
#  https://nautechsystems.io
#
#  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
#  You may not use this file except in compliance with the License.
#  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
#
#  Unless required by applicable law or agreed to in writing, software
#  distributed under the License is distributed on an "AS IS" BASIS,
#  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
#  See the License for the specific language governing permissions and
#  limitations under the License.
# -------------------------------------------------------------------------------------------------
"""
Contract and lifecycle tests for running a `LiveNode` on a caller-owned asyncio loop.
"""

import asyncio
import gc
import os
import signal
import sys
import threading
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from http.server import BaseHTTPRequestHandler
from http.server import ThreadingHTTPServer
from pathlib import Path
from textwrap import dedent

import pytest
from strategies.acceptance import DualTimer
from strategies.acceptance import DualTimerConfig

from nautilus_trader.common import Cache
from nautilus_trader.common import DataActor
from nautilus_trader.common import Environment
from nautilus_trader.infrastructure import RedisCacheConfig
from nautilus_trader.live import ExecutionClientConfig
from nautilus_trader.live import LiveExecutionEngineConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.live import LiveNodeConfig
from nautilus_trader.live import LiveNodeHandle
from nautilus_trader.live import LiveRiskEngineConfig
from nautilus_trader.live import NodeState
from nautilus_trader.live.clients import ExecutionClient
from nautilus_trader.live.clients import ExecutionClientFactory
from nautilus_trader.model import AccountBalance
from nautilus_trader.model import AccountId
from nautilus_trader.model import AccountType
from nautilus_trader.model import Currency
from nautilus_trader.model import CurrencyPair
from nautilus_trader.model import InstrumentId
from nautilus_trader.model import Money
from nautilus_trader.model import OmsType
from nautilus_trader.model import OrderSide
from nautilus_trader.model import OrderStatus
from nautilus_trader.model import Price
from nautilus_trader.model import Quantity
from nautilus_trader.model import Symbol
from nautilus_trader.model import TraderId
from nautilus_trader.model import TradingState
from nautilus_trader.model import VenueOrderId
from nautilus_trader.portfolio import Portfolio
from nautilus_trader.testkit.functions import eventually
from nautilus_trader.trading import Strategy


STOP_TIMEOUT_SECS = 10.0

pytestmark = pytest.mark.asyncio


def build_node(trader_id: str) -> LiveNode:
    """
    Build node.
    """
    return LiveNode.build(
        "TEST",
        LiveNodeConfig(
            trader_id=TraderId(trader_id),
            environment=Environment.SANDBOX,
            exec_engine=LiveExecutionEngineConfig(reconciliation=False),
            timeout_connection_secs=0,
            timeout_reconciliation_secs=0,
            timeout_portfolio_secs=0,
            timeout_disconnection_secs=0,
            delay_post_stop_secs=0,
        ),
    )


async def stop_and_await(handle: LiveNodeHandle, task: asyncio.Task) -> None:
    """
    Stop and await.
    """
    handle.stop()
    async with asyncio.timeout(STOP_TIMEOUT_SECS):
        await task


async def test_run_async_completes_after_handle_stop() -> None:
    """
    Test run async completes after handle stop.
    """
    node = build_node("HOSTED-001")
    handle = node.handle()

    assert handle.state == NodeState.IDLE
    assert handle.is_running is False
    assert handle.is_stopping is False

    task = asyncio.create_task(node.run_async())
    await eventually(lambda: handle.is_running, timeout_secs=10.0)

    assert handle.is_running is True
    assert handle.state == NodeState.RUNNING

    await stop_and_await(handle, task)

    assert handle.is_running is False
    assert handle.is_stopping is True
    assert handle.state == NodeState.STOPPED
    assert task.done() is True
    assert task.exception() is None


@pytest.mark.parametrize("launch", ["owned", "worker", "async"])
def test_startup_signal_reaches_actor_after_strategy_returns(launch: str) -> None:  # noqa: C901 - Keep both components and their launch thread in the same trace.
    """
    Deliver nested startup signals through the native runner and the asyncio driver.
    """
    trace = []

    class Receiver(DataActor):
        def on_start(self):
            self.subscribe_signal("startup")

        def on_signal(self, signal):
            trace.append(signal.value)
            self.publish_signal("response", "reply")
            trace.append("actor returned")

    class Publisher(Strategy):
        def on_start(self):
            self.subscribe_signal("response")
            self.publish_signal("startup", "ready")
            trace.append("strategy started")

        def on_signal(self, signal):
            trace.append(signal.value)
            self.shutdown_system("reply received")

        def on_stop(self):
            trace.append("strategy stopped")

    def run():
        node = build_node("SIGNAL-001")
        node.add_actor(Receiver())
        node.add_strategy(Publisher())
        handle = node.handle()

        def stop_at_deadline():
            trace.append("deadline expired")
            handle.stop()

        deadline = threading.Timer(STOP_TIMEOUT_SECS, stop_at_deadline)
        deadline.start()
        try:
            if launch == "async":

                async def hosted(node: LiveNode) -> None:
                    await node.run_async()

                asyncio.run(hosted(node))
            else:
                node.run()

            assert handle.state == NodeState.STOPPED
        finally:
            deadline.cancel()
            deadline.join()
            try:
                node.dispose()
            finally:
                # Release process ownership on this thread even if Python retains the frame
                del node

    if launch == "worker":
        asyncio.run(asyncio.to_thread(run))
        build_node("SIGNAL-003").dispose()
    else:
        run()

    assert trace == ["strategy started", "ready", "actor returned", "reply", "strategy stopped"]


async def test_host_task_signal_is_delivered_after_publication_returns() -> None:
    """
    Deliver a host task's queued signal while an idle node waits for work.
    """
    started = asyncio.Event()
    delivered = asyncio.Event()
    trace = []

    class Receiver(DataActor):
        def on_start(self):
            self.subscribe_signal("host")
            started.set()

        def on_signal(self, signal):
            trace.append(signal.value)
            delivered.set()

    node = build_node("SIGNAL-002")
    receiver = Receiver()
    node.add_actor(receiver)
    handle = node.handle()
    task = asyncio.create_task(node.run_async())
    try:
        async with asyncio.timeout(STOP_TIMEOUT_SECS):
            await started.wait()
            receiver.publish_signal("host", "delivered")
            trace.append("returned")
            await delivered.wait()
    finally:
        await stop_and_await(handle, task)

    assert trace == ["returned", "delivered"]
    assert handle.state == NodeState.STOPPED


async def test_run_async_requires_the_node_and_rejects_a_second_run() -> None:
    """
    Test run async requires the node and rejects a second run.
    """
    node = build_node("HOSTED-002")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)

        # The run owns the node, so a concurrent run is refused.
        with pytest.raises(RuntimeError, match="run_async"):
            node.run_async()
    finally:
        await stop_and_await(handle, task)

    # The node comes back once the run finishes, but a node runs only once.
    with pytest.raises(RuntimeError, match="cannot be run from state Stopped"):
        node.run_async()


async def test_node_accessors_fail_clearly_once_the_run_owns_the_node() -> None:
    """
    Test node accessors fail clearly once the run owns the node.
    """
    node = build_node("HOSTED-003")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    await eventually(lambda: handle.is_running, timeout_secs=10.0)

    for accessor in ("cache", "portfolio", "trader_id", "environment"):
        with pytest.raises(RuntimeError, match="run_async"):
            getattr(node, accessor)

    with pytest.raises(RuntimeError, match="run_async"):
        node.stop()

    # `is_running` answers from the handle, so it stays truthful while the run holds the node.
    assert node.is_running is True

    await stop_and_await(handle, task)


async def test_handles_captured_before_the_run_stay_usable_during_it() -> None:
    """
    Test handles captured before the run stay usable during it.
    """
    node = build_node("HOSTED-004")
    cache = node.cache
    portfolio = node.portfolio
    handle = node.handle()

    assert isinstance(cache, Cache)
    assert isinstance(portfolio, Portfolio)

    task = asyncio.create_task(node.run_async())
    await eventually(lambda: handle.is_running, timeout_secs=10.0)

    assert cache.orders() == []
    assert cache.positions() == []
    assert portfolio.is_initialized() is False  # No execution clients configured
    assert handle.state == NodeState.RUNNING

    await stop_and_await(handle, task)

    assert cache.orders() == []


async def test_run_async_returns_a_coroutine_accepted_by_create_task() -> None:
    """
    Test run async returns a coroutine accepted by create task.
    """
    node = build_node("HOSTED-005")
    handle = node.handle()
    run = node.run_async()

    assert asyncio.iscoroutine(run) is True

    # `create_task` rejects non-coroutine awaitables, so this is the contract users rely on.
    task = asyncio.create_task(run)
    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)
    finally:
        await stop_and_await(handle, task)


async def test_cancellation_shuts_down_then_propagates() -> None:
    """
    Test cancellation shuts down then propagates.
    """
    node = build_node("HOSTED-006")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    await eventually(lambda: handle.is_running, timeout_secs=10.0)
    assert handle.state == NodeState.RUNNING

    task.cancel()

    # Cancellation requests a graceful stop and only then propagates, so cleanup completes
    # without the caller losing normal cancellation semantics.
    with pytest.raises(asyncio.CancelledError):
        await task

    assert task.cancelled() is True
    assert handle.state == NodeState.STOPPED
    assert handle.is_running is False


async def test_repeated_cancellation_does_not_abandon_the_node() -> None:
    """
    Test repeated cancellation does not abandon the node.
    """
    node = build_node("HOSTED-007")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)
    except TimeoutError:
        await stop_and_await(handle, task)
        raise

    for _ in range(3):
        task.cancel()
        await asyncio.sleep(0)

    with pytest.raises(asyncio.CancelledError):
        await task

    # Repeated cancellation must not drop a running node mid-shutdown.
    assert handle.state == NodeState.STOPPED


async def test_asyncio_timeout_around_a_run_reports_timeout() -> None:
    """
    Test asyncio timeout around a run reports timeout.
    """
    node = build_node("HOSTED-013")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)
    except TimeoutError:
        await stop_and_await(handle, task)
        raise

    # `asyncio.timeout` cancels the task and needs the cancellation back to raise TimeoutError.
    with pytest.raises(TimeoutError):
        async with asyncio.timeout(0.2):
            await task

    assert handle.state == NodeState.STOPPED


async def test_unawaited_run_returns_the_node_to_the_wrapper() -> None:
    """
    Test unawaited run returns the node to the wrapper.
    """
    node = build_node("HOSTED-014")

    run = node.run_async()

    # The node is lent to the run as soon as `run_async` returns.
    with pytest.raises(RuntimeError, match="run_async"):
        _ = node.trader_id

    run.close()
    del run
    gc.collect()

    # Dropping an unstarted run must not strand the node.
    assert node.trader_id == TraderId("HOSTED-014")
    node.dispose()


async def test_second_node_construction_is_rejected_while_hosted() -> None:
    """
    Reject a second construction while a node runs on the host loop.
    """
    first = build_node("HOSTED-015")
    handle = first.handle()

    task = asyncio.create_task(first.run_async())
    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)

        # Thread-local runner senders and msgbus mean two hosted nodes would cross-wire silently.
        with pytest.raises(RuntimeError, match="A LiveNode already exists"):
            build_node("HOSTED-016")
    finally:
        await stop_and_await(handle, task)

    first.dispose()
    del first

    second = build_node("HOSTED-016")
    second_handle = second.handle()
    second_task = asyncio.create_task(second.run_async())
    try:
        await eventually(lambda: second_handle.is_running, timeout_secs=10.0)
        assert second_handle.state == NodeState.RUNNING
    finally:
        await stop_and_await(second_handle, second_task)

    assert second_handle.state == NodeState.STOPPED


async def test_handle_remains_available_while_the_run_owns_the_node() -> None:
    """
    Test handle remains available while the run owns the node.
    """
    node = build_node("HOSTED-017")

    task = asyncio.create_task(node.run_async())
    await eventually(lambda: node.is_running, timeout_secs=10.0)

    # The consumed-node error tells users to reach for `handle()`, so it must not fail too.
    handle = node.handle()
    assert handle.state == NodeState.RUNNING

    await stop_and_await(handle, task)


async def test_hosted_run_leaves_the_python_sigint_handler_untouched() -> None:
    """
    Test hosted run leaves the python sigint handler untouched.
    """
    node = build_node("HOSTED-008")
    handle = node.handle()
    original = signal.getsignal(signal.SIGINT)

    task = asyncio.create_task(node.run_async())
    try:
        await eventually(lambda: handle.is_running, timeout_secs=10.0)
        assert signal.getsignal(signal.SIGINT) is original
    finally:
        await stop_and_await(handle, task)

    assert signal.getsignal(signal.SIGINT) is original


async def test_host_loop_keeps_running_while_the_node_runs() -> None:
    """
    Test host loop keeps running while the node runs.
    """
    node = build_node("HOSTED-009")
    handle = node.handle()
    ticks = 0

    async def host_work() -> None:
        """
        Host work.
        """
        nonlocal ticks

        while True:
            ticks += 1
            await asyncio.sleep(0.005)

    worker = asyncio.create_task(host_work())
    task = asyncio.create_task(node.run_async())

    try:
        await asyncio.sleep(0.3)
        assert ticks > 5, "the node starved the host loop"
    finally:
        worker.cancel()
        await stop_and_await(handle, task)


async def test_strategy_timers_and_orders_are_serviced_by_the_host_loop() -> None:
    """
    Test strategy timers and orders are serviced by the host loop.
    """
    node = build_node("HOSTED-010")
    cache = node.cache
    handle = node.handle()

    strategy = DualTimer(
        DualTimerConfig(
            instrument_id="AUD/USD.SIM",
            trade_size="100000",
            alert_iso=(datetime.now(UTC) + timedelta(seconds=1)).isoformat(),
        ),
    )

    node.add_strategy(strategy)

    task = asyncio.create_task(node.run_async())

    await eventually(lambda: strategy.fired_a and strategy.fired_b, timeout_secs=10.0)

    orders = cache.orders(strategy_id=strategy.strategy_id)

    assert strategy.fired_a is True
    assert strategy.fired_b is True
    assert len(orders) == 2
    assert {order.side for order in orders} == {OrderSide.BUY, OrderSide.SELL}
    assert {order.status for order in orders} == {OrderStatus.DENIED}

    await stop_and_await(handle, task)

    assert strategy.is_stopped() is True


async def test_handle_stop_is_idempotent_and_safe_before_the_run() -> None:
    """
    Test handle stop is idempotent and safe before the run.
    """
    node = build_node("HOSTED-012")
    handle = node.handle()

    handle.stop()
    handle.stop()

    assert handle.is_stopping is True

    task = asyncio.create_task(node.run_async())

    async with asyncio.timeout(10.0):
        await task

    assert handle.state == NodeState.STOPPED


@pytest.mark.filterwarnings("ignore::RuntimeWarning")
def test_run_async_outside_an_event_loop_is_rejected() -> None:
    """
    Reject ``run_async`` when no event loop is running.
    """
    node = build_node("HOSTED-011")

    try:
        with pytest.raises(RuntimeError, match="event loop"):
            node.run_async()

        # The node is still owned by the wrapper, so the failure left nothing consumed.
        assert node.trader_id == TraderId("HOSTED-011")
    finally:
        node.dispose()


async def test_cancellation_during_startup_stops_cleanly() -> None:
    """
    Cancel during startup and still reach a terminal state.
    """
    node = build_node("HOSTED-021")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    await asyncio.sleep(0)  # Let startup begin without letting it finish
    task.cancel()

    with pytest.raises(asyncio.CancelledError):
        async with asyncio.timeout(10.0):
            await task

    assert handle.is_running is False
    assert handle.state in (NodeState.STOPPED, NodeState.IDLE)

    # The node came back, so cleanup still works.
    node.dispose()


async def test_handle_stop_from_a_foreign_thread() -> None:
    """
    The handle is documented as thread-safe, including from signal handlers.
    """
    node = build_node("HOSTED-018")
    handle = node.handle()

    task = asyncio.create_task(node.run_async())
    await eventually(lambda: handle.is_running, timeout_secs=10.0)
    assert handle.state == NodeState.RUNNING

    stopper = threading.Thread(target=handle.stop)
    stopper.start()
    stopper.join(timeout=5.0)

    async with asyncio.timeout(10.0):
        await task

    assert handle.state == NodeState.STOPPED


async def test_await_protocol_terminates_with_stop_iteration() -> None:
    """
    Drive the awaitable directly to check the terminal signal.
    """
    node = build_node("HOSTED-019")
    handle = node.handle()
    run = node.run_async()

    suspended = run.send(None)
    assert suspended is not None, "the run should suspend rather than finish immediately"

    handle.stop()

    # Step until completion; the terminal signal must be StopIteration, never a returned value.
    # PEP 479 turns a StopIteration escaping a coroutine into RuntimeError, so catch it here.
    async def drive_to_completion() -> bool:
        """
        Drive to completion.
        """
        async with asyncio.timeout(10.0):
            while True:
                try:
                    yielded = run.send(None)
                except StopIteration:
                    return True
                assert yielded is not None, "the run yielded nothing while still running"
                await asyncio.sleep(0.01)

    assert await drive_to_completion() is True

    assert handle.state == NodeState.STOPPED


async def test_cache_database_backing_is_rejected_on_a_host_loop() -> None:
    """
    Reject Redis and SQL cache backings on a host loop.
    """
    node = (
        LiveNode.builder("TEST", TraderId("HOSTED-020"), Environment.SANDBOX)
        .with_cache_database_factory(RedisCacheConfig())
        .with_reconciliation(reconciliation=False)
        .with_timeout_connection_secs(0)
        .build()
    )

    try:
        with pytest.raises(RuntimeError, match="cache database backing is not supported"):
            node.run_async()
    finally:
        node.dispose()


async def test_thrown_exception_stops_the_node_then_propagates() -> None:
    """
    An injected exception drives shutdown to completion first, then re-raises unchanged.
    """
    node = build_node("HOSTED-022")
    handle = node.handle()
    run = node.run_async()
    assert run.send(None) is not None

    async def drive_after_throw() -> None:
        """
        Drive after throw.
        """
        run.throw(ValueError("boom"))
        async with asyncio.timeout(10.0):
            while True:
                run.send(None)
                await asyncio.sleep(0.01)

    with pytest.raises(ValueError, match="boom"):
        await drive_after_throw()

    # Stopped before the exception surfaces, not merely asked to stop.
    assert handle.state == NodeState.STOPPED
    assert handle.is_running is False
    node.dispose()


def test_owned_run_installs_and_restores_the_python_signal_handler() -> None:
    """
    Check ``run()`` installs and restores the Python SIGINT handler.

    This does not observe the Rust-level listeners that `NodeRunMode` gates; those are installed
    with sigaction and are invisible to `signal.getsignal`.

    """
    node = build_node("HOSTED-023")
    handle = node.handle()
    original = signal.getsignal(signal.SIGINT)
    observed: dict[str, object] = {}

    def observe_then_stop() -> None:
        """
        Observe then stop.
        """
        deadline = time.monotonic() + 30.0
        while not handle.is_running and time.monotonic() < deadline:
            time.sleep(0.01)
        observed["during_run"] = signal.getsignal(signal.SIGINT)
        handle.stop()

    watcher = threading.Thread(target=observe_then_stop, daemon=True)
    watcher.start()

    node.run()  # Owned mode blocks this thread until the handle stops it
    watcher.join(timeout=30.0)

    assert observed["during_run"] is not original, "owned mode did not install a SIGINT handler"
    assert signal.getsignal(signal.SIGINT) is original, "owned mode did not restore the handler"

    node.dispose()


@pytest.mark.skipif(os.name != "posix", reason="requires POSIX process signals")
async def test_owned_run_observes_sigint_during_client_startup(tmp_path: Path) -> None:
    """
    Handle SIGINT while a data client is still connecting.
    """
    received = threading.Event()
    release = threading.Event()

    class HeldResponse(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            received.set()
            release.wait(timeout=15)
            self.send_error(400, "startup probe complete")

    code = dedent("""
        import sys

        from nautilus_trader.adapters.derive import DeriveDataClientConfig, DeriveDataClientFactory, DeriveEnvironment
        from nautilus_trader.common import Environment
        from nautilus_trader.live import LiveNode, NodeState
        from nautilus_trader.model import TraderId

        node = (
            LiveNode.builder("SIGINT-TEST", TraderId("TESTER-001"), Environment.SANDBOX)
            .with_delay_post_stop_secs(0)
            .add_data_client(None, DeriveDataClientFactory(), DeriveDataClientConfig(
                environment=DeriveEnvironment.TESTNET, currencies=["ETH"], base_url_rest=sys.argv[1],
            ))
            .build()
        )
        handle = node.handle()
        try:
            node.run()
        except RuntimeError as e:
            assert str(e) == "Failed to connect data clients: DERIVE", e
        assert handle.state == NodeState.STOPPED
        """)

    with ThreadingHTTPServer(("127.0.0.1", 0), HeldResponse) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        log_path = tmp_path / "startup.log"

        def read_log() -> str:
            return log_path.read_text(encoding="utf-8", errors="replace")

        with log_path.open("wb") as log:
            address = f"http://127.0.0.1:{server.server_port}"
            process = await asyncio.create_subprocess_exec(
                sys.executable,
                "-c",
                code,
                address,
                stdout=log,
                stderr=asyncio.subprocess.STDOUT,
            )
            try:
                assert await asyncio.to_thread(received.wait, 20), read_log()
                process.send_signal(signal.SIGINT)
                await eventually(
                    lambda: "Received SIGINT, shutting down" in read_log(),
                    timeout_secs=8.0,
                )
                release.set()
                assert await asyncio.wait_for(process.wait(), timeout=15) == 0, read_log()
            finally:
                release.set()

                if process.returncode is None:
                    process.kill()
                    await process.wait()
                server.shutdown()
                thread.join()


async def test_closing_a_run_on_a_live_loop_does_not_block_it() -> None:
    """
    `close` must not drive shutdown inline while the host loop is running.

    Driving inline there would stall every host callback for up to the close-drive
    timeout.

    """
    node = build_node("HOSTED-025")
    handle = node.handle()
    run = node.run_async()
    assert run.send(None) is not None

    async with asyncio.timeout(10.0):
        while not handle.is_running:
            run.send(None)
            await asyncio.sleep(0.01)

    started = time.perf_counter()
    run.close()
    elapsed = time.perf_counter() - started

    assert elapsed < 1.0, f"close blocked the loop for {elapsed:.2f}s"
    assert handle.is_stopping is True

    # The node comes back even though shutdown was not driven to completion here.
    node.dispose()


def test_close_after_the_loop_stops_drives_shutdown_inline() -> None:
    """
    Drive shutdown inline when ``close`` runs with no loop.

    This is the host-loop-teardown half of the contract: a loop abandoned without cancelling its
    tasks leaves the run suspended, and nothing else will ever resume it.

    """
    node = build_node("HOSTED-026")
    handle = node.handle()
    loop = asyncio.new_event_loop()
    holder: dict[str, object] = {}

    async def start_and_stop_the_loop() -> None:
        """
        Start and stop the loop.
        """
        run = node.run_async()
        holder["run"] = run
        async with asyncio.timeout(10.0):
            while not handle.is_running:
                run.send(None)
                await asyncio.sleep(0.01)
        loop.stop()

    try:
        holder["task"] = loop.create_task(start_and_stop_the_loop())
        loop.run_forever()

        assert loop.is_running() is False
        assert handle.is_running is True, "the run should still be suspended mid-flight"

        holder["run"].close()

        assert handle.state == NodeState.STOPPED, "close did not drive shutdown inline"
        assert node.trader_id == TraderId("HOSTED-026"), "the node was not returned"
    finally:
        loop.close()
        node.dispose()


async def test_late_run_collection_does_not_release_another_nodes_thread() -> None:
    """
    Collecting a completed run must not release a newer node's thread reservation.
    """
    first = build_node("HOSTED-027")
    first_handle = first.handle()

    # Keep a strong reference so the completed run is not collected yet.
    first_run = first.run_async()
    first_task = asyncio.create_task(first_run)
    try:
        await eventually(lambda: first_handle.is_running, timeout_secs=10.0)
    finally:
        await stop_and_await(first_handle, first_task)

    first.dispose()
    del first
    second = build_node("HOSTED-028")
    second_handle = second.handle()
    second_task = asyncio.create_task(second.run_async())
    await eventually(lambda: second_handle.is_running, timeout_secs=10.0)
    assert second_handle.state == NodeState.RUNNING

    # Collect the first run now, while the second is live.
    del first_run, first_task
    gc.collect()

    with pytest.raises(RuntimeError, match="A LiveNode already exists"):
        build_node("HOSTED-029")

    await stop_and_await(second_handle, second_task)
    second.dispose()


async def test_concurrent_stop_calls_from_many_threads_resolve_once() -> None:
    """
    The handle is documented as safe from any thread, including a signal handler.

    A stop storm must resolve the run exactly once and leave the node terminal, rather
    than racing the shutdown sequence or resolving the awaiting task more than once.

    """
    node = build_node("HOSTED-030")
    handle = node.handle()

    # A double resolve surfaces as InvalidStateError inside a loop callback, which asyncio logs
    # and swallows, so collect those rather than relying on the await to fail.
    loop_errors: list[dict] = []
    loop = asyncio.get_running_loop()
    previous_handler = loop.get_exception_handler()
    loop.set_exception_handler(lambda _loop, context: loop_errors.append(context))

    try:
        task = asyncio.create_task(node.run_async())
        await eventually(lambda: handle.is_running, timeout_secs=10.0)
        assert handle.state == NodeState.RUNNING

        def spam_stop() -> None:
            """
            Spam stop.
            """
            for _ in range(200):
                handle.stop()

        threads = [threading.Thread(target=spam_stop, daemon=True) for _ in range(8)]
        for thread in threads:
            thread.start()

        for thread in threads:
            # Joining on the loop thread would block the node it is waiting for.
            await asyncio.to_thread(thread.join, 10.0)

        async with asyncio.timeout(20.0):
            await task
    finally:
        # The loop is session scoped, so a leaked collector would swallow later tests' errors.
        loop.set_exception_handler(previous_handler)

    assert handle.state == NodeState.STOPPED
    assert handle.is_running is False
    assert task.exception() is None
    assert loop_errors == [], f"loop callbacks raised: {loop_errors}"

    node.dispose()


async def test_repeated_node_lifecycles_on_one_loop() -> None:
    """
    Run nodes back to back on one loop without wedging.

    This is the shape that catches a regression in guard release or node restoration,
    where a completed run leaves state behind that blocks or corrupts the next one.

    """
    observed: list[tuple[NodeState, NodeState]] = []

    for i in range(5):
        node = build_node(f"HOSTED-CYCLE-{i}")
        handle = node.handle()

        task = asyncio.create_task(node.run_async())
        await eventually(lambda handle=handle: handle.is_running, timeout_secs=15.0)

        running = handle.state
        handle.stop()
        async with asyncio.timeout(15.0):
            await task

        # The node must come back to its wrapper, not merely stop.
        assert node.trader_id == TraderId(f"HOSTED-CYCLE-{i}")

        observed.append((running, handle.state))
        node.dispose()
        del node

    assert observed == [(NodeState.RUNNING, NodeState.STOPPED)] * 5


def _sim_currency_pair() -> CurrencyPair:
    return CurrencyPair(
        instrument_id=InstrumentId.from_str("EUR/USD.SIM"),
        raw_symbol=Symbol("EUR/USD"),
        base_currency=Currency.from_str("EUR"),
        quote_currency=Currency.from_str("USD"),
        price_precision=5,
        size_precision=0,
        price_increment=Price.from_str("0.00001"),
        size_increment=Quantity.from_int(1),
        ts_event=0,
        ts_init=0,
    )


class _RecordingExecutionClient(ExecutionClient):
    def __init__(
        self,
        *,
        instrument: CurrencyPair,
        events: dict[str, list],
        **kwargs: object,
    ) -> None:
        super().__init__(**kwargs)
        self._instrument = instrument
        self._events = events
        self._venue_seq = 0

    async def _connect(self) -> None:
        self._events["connects"].append(1)
        self._handle_instrument(self._instrument)
        self.generate_account_state(
            balances=[
                AccountBalance(
                    Money.from_str("1000000 USD"),
                    Money.from_str("0 USD"),
                    Money.from_str("1000000 USD"),
                ),
            ],
            margins=[],
            reported=True,
            ts_event=self.clock.timestamp_ns(),
        )

    async def _disconnect(self) -> None:
        return None

    async def _submit_order(self, command) -> None:
        self._venue_seq += 1
        order = command.order
        self._events["submitted"].append(order.client_order_id)
        self.generate_order_submitted(order)
        self.generate_order_accepted(
            order,
            VenueOrderId(f"V-{self._venue_seq}"),
            self.clock.timestamp_ns(),
        )

    async def _modify_order(self, command) -> None:
        self._events["modified"].append(command.client_order_id)

    async def _cancel_order(self, command) -> None:
        self._events["canceled"].append(command.client_order_id)
        order = self.cache.order(command.client_order_id)
        if order is not None and order.venue_order_id is not None:
            self.generate_order_canceled(
                order,
                order.venue_order_id,
                self.clock.timestamp_ns(),
            )


class _RecordingExecutionFactory(ExecutionClientFactory):
    def __init__(
        self,
        instrument: CurrencyPair,
        account_id: AccountId,
        events: dict[str, list],
    ) -> None:
        self._instrument = instrument
        self._account_id = account_id
        self._events = events

    def create(self, **kwargs: object) -> _RecordingExecutionClient:
        return _RecordingExecutionClient(
            **kwargs,
            instrument=self._instrument,
            events=self._events,
            venue=self._instrument.id.venue,
            account_id=self._account_id,
            account_type=AccountType.CASH,
            oms_type=OmsType.NETTING,
            base_currency=Currency.from_str("USD"),
        )


async def test_live_node_initial_halted_and_runtime_trading_state_transitions() -> None:
    """
    Start a hosted node in HALTED and exercise runtime trading state transitions.
    """
    instrument = _sim_currency_pair()

    events: dict[str, list] = {
        "connects": [],
        "submitted": [],
        "modified": [],
        "canceled": [],
        "denied": [],
        "modify_denied": [],
        "accepted": [],
        "canceled_events": [],
    }

    class ProbeStrategy(Strategy):
        def on_start(self) -> None:
            self.subscribe_signal("action")
            order = self.order_factory.limit(
                instrument.id,
                OrderSide.BUY,
                Quantity.from_int(10),
                Price.from_str("1.10000"),
            )
            self.submit_order(order)

        def on_signal(self, signal) -> None:
            if signal.value == "submit":
                order = self.order_factory.limit(
                    instrument.id,
                    OrderSide.BUY,
                    Quantity.from_int(10),
                    Price.from_str("1.10000"),
                )
                self.last_order_id = order.client_order_id
                self.submit_order(order)
            elif signal.value == "modify":
                self.modify_order(self.last_order_id, quantity=Quantity.from_int(20))
            elif signal.value == "cancel":
                self.cancel_order(self.last_order_id)

        def on_order_denied(self, event) -> None:
            events["denied"].append((event.client_order_id, event.reason))

        def on_order_modify_denied(self, event) -> None:
            events["modify_denied"].append((event.client_order_id, event.reason))

        def on_order_accepted(self, event) -> None:
            events["accepted"].append(event.client_order_id)

        def on_order_canceled(self, event) -> None:
            events["canceled_events"].append(event.client_order_id)

    factory = _RecordingExecutionFactory(instrument, AccountId("SIM-001"), events)
    node = (
        LiveNode.builder("TRADING-STATE-001", TraderId("TRADING-STATE-001"), Environment.SANDBOX)
        .with_risk_engine_config(LiveRiskEngineConfig(initial_trading_state=TradingState.HALTED))
        .with_exec_engine_config(LiveExecutionEngineConfig(reconciliation=False))
        .with_timeout_connection_secs(5)
        .with_timeout_reconciliation_secs(0)
        .with_timeout_portfolio_secs(0)
        .with_timeout_disconnection_secs(5)
        .with_delay_post_stop_secs(0)
        .add_exec_client("SIM", factory, ExecutionClientConfig())
        .build()
    )
    strategy = ProbeStrategy()
    node.add_strategy(strategy)
    handle = node.handle()

    assert handle.trading_state == TradingState.HALTED

    task = asyncio.create_task(node.run_async())
    try:
        await eventually(
            lambda: handle.is_running and len(events["denied"]) == 1,
            timeout_secs=10.0,
        )
        assert "TRADING_HALTED" in events["denied"][0][1]
        assert events["submitted"] == []

        # Wait for idle timer sync before submitting
        handle.set_trading_state(TradingState.ACTIVE)
        await eventually(
            lambda: handle.trading_state == TradingState.ACTIVE,
            timeout_secs=10.0,
        )
        strategy.publish_signal("action", "submit")
        await eventually(lambda: len(events["accepted"]) == 1, timeout_secs=10.0)
        assert len(events["connects"]) == 1
        assert len(events["submitted"]) == 1

        handle.set_trading_state(TradingState.HALTED)
        strategy.publish_signal("action", "modify")
        await eventually(
            lambda: (
                handle.trading_state == TradingState.HALTED and len(events["modify_denied"]) == 1
            ),
            timeout_secs=10.0,
        )
        assert "TRADING_HALTED" in events["modify_denied"][0][1]
        assert events["modified"] == []

        strategy.publish_signal("action", "cancel")
        await eventually(lambda: len(events["canceled_events"]) == 1, timeout_secs=10.0)
        assert len(events["canceled"]) == 1

        handle.set_trading_state(TradingState.REDUCING)
        strategy.publish_signal("action", "submit")
        await eventually(
            lambda: handle.trading_state == TradingState.REDUCING and len(events["denied"]) == 2,
            timeout_secs=10.0,
        )
        assert "TRADING_STATE_REDUCING" in events["denied"][1][1]
    finally:
        await stop_and_await(handle, task)
        node.dispose()

    assert handle.state == NodeState.STOPPED
    with pytest.raises(RuntimeError, match="no longer accepting"):
        handle.set_trading_state(TradingState.ACTIVE)


async def test_live_node_pre_run_handle_halt_applies_before_strategy_start() -> None:
    """
    Verify pre-run handle halt applies before strategy on_start.
    """
    instrument = _sim_currency_pair()

    events: dict[str, list] = {
        "connects": [],
        "submitted": [],
        "modified": [],
        "canceled": [],
    }

    denied: list = []

    class SubmitOnStartStrategy(Strategy):
        def on_start(self) -> None:
            order = self.order_factory.limit(
                instrument.id,
                OrderSide.BUY,
                Quantity.from_int(10),
                Price.from_str("1.10000"),
            )
            self.submit_order(order)

        def on_order_denied(self, event) -> None:
            denied.append((event.client_order_id, event.reason))

    factory = _RecordingExecutionFactory(instrument, AccountId("SIM-002"), events)
    node = (
        LiveNode.builder("TRADING-STATE-002", TraderId("TRADING-STATE-002"), Environment.SANDBOX)
        .with_exec_engine_config(LiveExecutionEngineConfig(reconciliation=False))
        .with_timeout_connection_secs(5)
        .with_timeout_reconciliation_secs(0)
        .with_timeout_portfolio_secs(0)
        .with_timeout_disconnection_secs(5)
        .with_delay_post_stop_secs(0)
        .add_exec_client("SIM", factory, ExecutionClientConfig())
        .build()
    )
    node.add_strategy(SubmitOnStartStrategy())
    handle = node.handle()

    assert handle.trading_state == TradingState.ACTIVE
    handle.set_trading_state(TradingState.HALTED)

    task = asyncio.create_task(node.run_async())
    try:
        await eventually(lambda: handle.is_running and len(denied) == 1, timeout_secs=10.0)
    finally:
        await stop_and_await(handle, task)
        node.dispose()

    assert handle.trading_state == TradingState.HALTED
    assert events["submitted"] == []
    assert "TRADING_HALTED" in denied[0][1]
