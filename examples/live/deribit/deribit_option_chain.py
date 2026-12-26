#!/usr/bin/env python3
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
Example: Subscribe to an option chain slice for BTC options on Deribit.

On start, this actor:
1. Queries the cache for all BTC option instruments
2. Finds the nearest expiry
3. Builds an OptionSeriesId for that expiry
4. Subscribes to an option chain with 3 strikes above and 3 below ATM
5. Uses the option ticker reference price as the ATM source
6. Logs received OptionChainSlice snapshots in the on_option_chain handler

"""

from __future__ import annotations

from typing import Any
from typing import Self

from nautilus_trader.adapters.deribit import DERIBIT
from nautilus_trader.adapters.deribit import DeribitDataClientConfig
from nautilus_trader.adapters.deribit import DeribitDataClientFactory
from nautilus_trader.adapters.deribit import DeribitEnvironment
from nautilus_trader.adapters.deribit import DeribitProductType
from nautilus_trader.common import DataActor
from nautilus_trader.common import Environment
from nautilus_trader.config import DataActorConfig
from nautilus_trader.config import ImportableActorConfig
from nautilus_trader.live import LiveNode
from nautilus_trader.model import ActorId
from nautilus_trader.model import ClientId
from nautilus_trader.model import OptionChainSlice
from nautilus_trader.model import OptionSeriesId
from nautilus_trader.model import StrikeRange
from nautilus_trader.model import TraderId


TRADER_ID = TraderId.from_str("CHAIN-001")
UNDERLYING = "BTC"
STRIKES_ABOVE = 3
STRIKES_BELOW = 3
SNAPSHOT_INTERVAL_MS = 2_000


class OptionChainTesterConfig(DataActorConfig):
    """
    Collect option chain tester config tests.
    """

    def __new__(cls, *args: Any, **kwargs: Any) -> Self:
        """
        Create a new instance.
        """
        # `actor_id` shares the base field name but widens the type to accept a string,
        # so keep it from the base constructor, which validates it as an `ActorId`
        kwargs.pop("actor_id", None)
        return super().__new__(cls, *args, **kwargs)

    def __init__(
        self,
        *,
        underlying: str = UNDERLYING,
        strikes_above: int = STRIKES_ABOVE,
        strikes_below: int = STRIKES_BELOW,
        snapshot_interval_ms: int = SNAPSHOT_INTERVAL_MS,
        actor_id: ActorId | str | None = None,
        log_events: bool = True,
        log_commands: bool = True,
    ) -> None:
        """
        Initialize the instance.
        """
        self.actor_id = ActorId.from_str(actor_id) if isinstance(actor_id, str) else actor_id
        self.log_events = log_events
        self.log_commands = log_commands
        self.underlying = underlying
        self.strikes_above = strikes_above
        self.strikes_below = strikes_below
        self.snapshot_interval_ms = snapshot_interval_ms


class OptionChainTester(DataActor):
    """
    Subscribes to an option chain and logs periodic snapshots.
    """

    def __init__(self, config: OptionChainTesterConfig) -> None:
        """
        Initialize the instance.
        """
        super().__init__(config)
        self._underlying = config.underlying
        self._strikes_above = config.strikes_above
        self._strikes_below = config.strikes_below
        self._snapshot_interval_ms = config.snapshot_interval_ms
        self._series_id: OptionSeriesId | None = None

    def on_start(self) -> None:
        """
        On start.
        """
        instruments = self.cache.instruments()

        # Collect option instruments: (instrument, settlement_currency, expiry_ns)
        # Filter out already-expired options
        now_ns = self.clock.timestamp_ns()
        options = []

        for inst in instruments:
            if str(inst.id.venue) != DERIBIT:
                continue

            if not hasattr(inst, "option_kind"):
                continue
            expiry = getattr(inst, "expiration_ns", None)
            if expiry is None or expiry <= now_ns:
                continue
            options.append((inst, str(inst.settlement_currency), expiry))

        if not options:
            log_msg = f"No {self._underlying} options found in cache"
            self.log.warning(log_msg)
            return

        # Find the nearest (soonest) future expiry
        nearest_expiry = min(exp for _, _, exp in options)

        # Find settlement currency for nearest expiry (prefer BTC-settled)
        btc_settled = next(
            (s for _, s, exp in options if exp == nearest_expiry and s == "BTC"),
            None,
        )
        settlement = btc_settled or next(s for _, s, exp in options if exp == nearest_expiry)

        # Count options at nearest expiry with matching settlement
        count = sum(1 for _, s, exp in options if exp == nearest_expiry and s == settlement)

        log_msg = (
            f"Found {count} {self._underlying} options at nearest expiry "
            f"(ts={nearest_expiry}, settlement={settlement})"
        )
        self.log.info(log_msg)

        # Build OptionSeriesId for the nearest expiry
        series_id = OptionSeriesId(
            DERIBIT,
            self._underlying,
            settlement,
            nearest_expiry,
        )

        self._series_id = series_id

        log_msg = f"Subscribing to option chain: {series_id}"
        self.log.info(log_msg)

        # Build StrikeRange
        strike_range = StrikeRange.atm_relative(
            strikes_above=self._strikes_above,
            strikes_below=self._strikes_below,
        )

        # Snapshot every 2 seconds (use None for raw stream mode)
        client_id = ClientId(DERIBIT)
        self.subscribe_option_chain(
            series_id=series_id,
            strike_range=strike_range,
            snapshot_interval_ms=self._snapshot_interval_ms,
            client_id=client_id,
        )

    def on_option_chain(self, slice: OptionChainSlice) -> None:
        """
        On option chain.
        """
        atm = slice.atm_strike or "-"
        log_msg = (
            f"OPTION_CHAIN | {slice.series_id} | atm={atm} | "
            f"calls={slice.call_count()} puts={slice.put_count()} | "
            f"strikes={slice.strike_count()}"
        )
        self.log.info(log_msg)

        for strike in slice.strikes():
            call = slice.get_call(strike)
            put = slice.get_put(strike)

            if call is not None and (q := call.quote) is not None:
                g = call.greeks
                if g is not None:
                    greeks_str = (
                        f"d={g.delta:.3f} g={g.gamma:.5f} v={g.vega:.2f} "
                        f"iv={((g.mark_iv or 0.0) * 100.0):.1f}%"
                    )
                else:
                    greeks_str = "-"
                call_info = f"bid={q.bid_price} ask={q.ask_price} [{greeks_str}]"
            else:
                call_info = "-"

            if put is not None and (q := put.quote) is not None:
                g = put.greeks
                if g is not None:
                    greeks_str = (
                        f"d={g.delta:.3f} g={g.gamma:.5f} v={g.vega:.2f} "
                        f"iv={((g.mark_iv or 0.0) * 100.0):.1f}%"
                    )
                else:
                    greeks_str = "-"
                put_info = f"bid={q.bid_price} ask={q.ask_price} [{greeks_str}]"
            else:
                put_info = "-"

            log_msg = f"  K={strike} | CALL: {call_info} | PUT: {put_info}"
            self.log.info(log_msg)

    def on_stop(self) -> None:
        """
        On stop.
        """
        if self._series_id is not None:
            self.unsubscribe_option_chain(
                series_id=self._series_id,
                client_id=ClientId(DERIBIT),
            )
            log_msg = f"Unsubscribed from option chain {self._series_id}"
            self.log.info(log_msg)


def main() -> None:
    """
    Run the example.
    """
    node = (
        LiveNode.builder("DERIBIT-OPTION-CHAIN-001", TRADER_ID, Environment.LIVE)
        .add_data_client(
            None,
            DeribitDataClientFactory(),
            DeribitDataClientConfig(
                product_types=[DeribitProductType.OPTION],
                environment=DeribitEnvironment.MAINNET,
            ),
        )
        .build()
    )
    node.add_actor_from_config(
        ImportableActorConfig(
            actor_path="deribit_option_chain:OptionChainTester",
            config_path="deribit_option_chain:OptionChainTesterConfig",
            config={
                "actor_id": "DERIBIT-OPTION-CHAIN-001",
                "underlying": UNDERLYING,
                "strikes_above": STRIKES_ABOVE,
                "strikes_below": STRIKES_BELOW,
                "snapshot_interval_ms": SNAPSHOT_INTERVAL_MS,
            },
        ),
    )

    node.run()


if __name__ == "__main__":
    main()
