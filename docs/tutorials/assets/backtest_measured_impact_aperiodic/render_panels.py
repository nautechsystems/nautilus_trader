"""
Render the modeled impact panel from Aperiodic history.

Set `APERIODIC_API_KEY` or enter the key when prompted. With Plotly, Kaleido, and Chrome
installed, run from the repository root:

    uv run --project python --no-sync --with plotly --with kaleido \
        python docs/tutorials/assets/backtest_measured_impact_aperiodic/render_panels.py

"""

import asyncio
import os
import sys
from getpass import getpass
from math import log10
from pathlib import Path
from statistics import quantiles

import plotly.graph_objects as go

from nautilus_trader.analysis.tearsheet import _write_figure


OUT = Path(__file__).resolve().parent
sys.path.insert(0, str(OUT.parents[3] / "examples" / "backtest"))
sys.path.insert(0, str(OUT.parent))

import aperiodic_measured_impact as tutorial
from orderbook_panels import COLORS
from orderbook_panels import apply_layout


NOTIONALS = [round(10 ** (3 + step / 20)) for step in range(61)]


def main() -> None:
    """
    Plot the modeled impact across hours for each order size.
    """
    api_key = os.environ.get("APERIODIC_API_KEY") or getpass("Aperiodic API key: ")
    history = asyncio.run(tutorial.load_history(api_key))
    model = tutorial.ImpactFillModel(history.impact, history.slippage)
    asks = [(row.ts_event, tutorial.measurement(row, "ask_price")) for row in history.l1_price]
    deciles = [
        quantiles(
            [float(model.impact(ts, notional / ask) * tutorial.BPS) for ts, ask in asks],
            n=10,
        )
        for notional in NOTIONALS
    ]

    figure = go.Figure()
    figure.add_scatter(
        x=NOTIONALS + NOTIONALS[::-1],
        y=[row[8] for row in deciles] + [row[0] for row in deciles[::-1]],
        name="10th to 90th percentile hour",
        fill="toself",
        opacity=0.25,
        mode="none",
        fillcolor=COLORS["primary"],
    )
    figure.add_scatter(
        x=NOTIONALS,
        y=[row[4] for row in deciles],
        name="Median hour",
        mode="lines",
        line={"width": 3, "color": COLORS["primary"]},
    )
    figure.update_layout(
        title_text="Modeled impact beyond the best quote",
        title_subtitle_text=(
            "Binance TSLAUSDT perpetual | Hourly, July to September 2026 | Both axes are logarithmic"
        ),
    )
    apply_layout(figure)
    fee = float(tutorial.TAKER_FEE * tutorial.BPS)
    figure.add_hline(y=fee, line_dash="dot", line_color=COLORS["muted"])
    figure.add_annotation(
        x=log10(NOTIONALS[0]),
        y=log10(fee),
        text="Taker fee in this tutorial",
        xanchor="left",
        yanchor="bottom",
        showarrow=False,
    )
    figure.update_xaxes(
        title_text="Order notional (USDT)",
        type="log",
        tickvals=[1_000, 10_000, 100_000, 1_000_000],
        ticktext=["1K", "10K", "100K", "1M"],
    )
    figure.update_yaxes(
        title_text="Impact (basis points)",
        type="log",
        tickvals=[0.2, 0.5, 1, 2, 5, 10, 20, 50],
        ticktext=["0.2", "0.5", "1", "2", "5", "10", "20", "50"],
    )
    _write_figure(figure, str(OUT / "panel_a_impact_by_size.png"))


if __name__ == "__main__":
    main()
