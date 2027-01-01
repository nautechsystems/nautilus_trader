"""
Render the chart for the NVDA news burst tutorial from the downloaded catalog.
"""

import sys
from pathlib import Path

from plotly.subplots import make_subplots

from nautilus_trader.analysis.tearsheet import _write_figure


OUT = Path(__file__).resolve().parent
sys.path.insert(0, str(OUT.parents[3] / "examples" / "live" / "gridnews"))
sys.path.insert(0, str(OUT.parent))

import nvda_news_burst as tutorial
from orderbook_panels import COLORS
from orderbook_panels import apply_layout


HOURS_BEFORE = 3
HOURS_AFTER = 5


def main() -> None:
    """
    Plot the price and headline count around the first burst.
    """
    instrument, bars, news = tutorial.load_catalog()
    bursts = tutorial.run_backtest(instrument, bars, news)
    if not bursts:
        raise SystemExit("The backtest found no bursts to plot")

    closes = tutorial.closes_by_time(bars)
    first = bursts[0].ts // tutorial.MINUTE * tutorial.MINUTE
    start = first - HOURS_BEFORE * 60 * tutorial.MINUTE
    end = first + HOURS_AFTER * 60 * tutorial.MINUTE
    minutes = [ts for ts in closes if start <= ts <= end]
    times = [tutorial.unix_nanos_to_dt(ts) for ts in minutes]

    # Count a repeated headline again only after it leaves the detector's memory
    counted: dict[str, int] = {}
    arrivals = []

    for item in news:
        title = item.data.title.strip().casefold()
        if tutorial.is_company_article(item.data) and (
            title not in counted or item.ts_init - counted[title] >= tutorial.LOOKBACK
        ):
            counted[title] = item.ts_init
            arrivals.append(item.ts_init)

    counts = [
        tutorial.count_headlines([ts for ts in arrivals if ts <= minute], minute)
        for minute in minutes
    ]
    thresholds = [
        max(tutorial.MIN_HEADLINES, tutorial.MIN_RATIO * expected) for _, expected in counts
    ]

    figure = make_subplots(rows=2, shared_xaxes=True, vertical_spacing=0.08)
    figure.add_scatter(
        x=times,
        y=[float(closes[ts]) for ts in minutes],
        name="NVDA-PERP close",
        line={"width": 2, "color": COLORS["primary"]},
        row=1,
        col=1,
    )
    figure.add_scatter(
        x=times,
        y=[recent for recent, _ in counts],
        name="Headlines in the last 15 minutes",
        fill="tozeroy",
        line={"width": 2, "color": COLORS["positive"], "shape": "hv"},
        row=2,
        col=1,
    )
    figure.add_scatter(
        x=times,
        y=thresholds,
        name="Needed for a burst",
        line={"width": 2, "color": COLORS["muted"], "dash": "dot"},
        row=2,
        col=1,
    )

    for burst in bursts:
        if start <= burst.ts <= end:
            figure.add_vline(
                x=tutorial.unix_nanos_to_dt(burst.ts),
                line_color=COLORS["negative"],
                line_width=2,
            )

    date = f"{tutorial.unix_nanos_to_dt(first):%d %B %Y}"
    figure.update_layout(
        title_text="NVDA news bursts and price",
        title_subtitle_text=f"Lighter NVDA-PERP | {date}, UTC | Red lines mark bursts",
    )
    apply_layout(figure, height=720)
    figure.update_yaxes(title_text="Price (USDC)", row=1, col=1)
    figure.update_yaxes(title_text="Headlines", rangemode="tozero", row=2, col=1)
    _write_figure(figure, str(OUT / "panel_a_bursts_and_price.png"))


if __name__ == "__main__":
    main()
