"""
Render the delta-neutral tutorials from a pair of observed option selections.
"""

import math
import os
import re
from pathlib import Path

import numpy as np
import plotly.graph_objects as go

PRIMARY = "#00cfbe"
POSITIVE = "#34d399"
NEGATIVE = "#ff6b6b"
NEUTRAL = "#a7aab5"
GRID = "#2c313a"

SELECTION = re.compile(
    r"Selected (call|put): (\S+) \(strike=([\d.]+)\) delta=(-?[\d.]+) underlying=([\d.]+)",
)


def parse_log(
    path: Path,
    venue: str,
) -> tuple[tuple[float, float, float], tuple[float, float, float]]:
    call = None

    for kind, symbol, strike, delta, underlying in SELECTION.findall(
        path.read_text(encoding="utf-8"),
    ):
        if not symbol.endswith(f".{venue}"):
            continue
        leg = (float(strike), float(delta), float(underlying))
        if kind == "call":
            call = leg
        elif call is not None:
            return call, leg
    raise ValueError(f"Missing {venue} call and put selections in {path}")


def apply_layout(fig: go.Figure, title: str, height: int = 480) -> None:
    fig.update_layout(
        template="plotly_dark",
        title={"text": title, "x": 0.02, "xanchor": "left"},
        paper_bgcolor="#1b1e22",
        plot_bgcolor="#1b1e22",
        font={"family": "Inter, system-ui, sans-serif", "size": 13},
        margin={"l": 60, "r": 30, "t": 92, "b": 50},
        height=height,
        width=1200,
        legend={
            "orientation": "h",
            "yanchor": "bottom",
            "y": 1.02,
            "xanchor": "right",
            "x": 1.0,
        },
    )
    fig.update_xaxes(gridcolor=GRID, zeroline=False)
    fig.update_yaxes(gridcolor=GRID, zeroline=False)


def panel_a_strangle_payoff(
    call_k: float,
    put_k: float,
    underlying: float,
    asset: str,
    currency: str,
) -> go.Figure:
    fig = go.Figure()
    premium = underlying * 0.01
    span = max(call_k, underlying * 1.1) - min(put_k, underlying * 0.9)
    s = np.linspace(
        min(put_k, underlying * 0.9) - span * 0.1,
        max(call_k, underlying * 1.1) + span * 0.1,
        300,
    )
    payoff = premium - np.maximum(s - call_k, 0) - np.maximum(put_k - s, 0)
    fig.add_trace(
        go.Scatter(
            x=s,
            y=payoff,
            mode="lines",
            name="Strangle pnl at expiry",
            line={"color": PRIMARY, "width": 2.0},
            fill="tozeroy",
            fillcolor="rgba(0, 207, 190, 0.15)",
        ),
    )
    fig.add_hline(y=0, line={"color": NEUTRAL, "dash": "dash", "width": 1})
    fig.add_vline(
        x=put_k,
        line={"color": POSITIVE, "dash": "dash", "width": 1.2},
        annotation_text=f"PUT strike {put_k:.0f}",
        annotation_position="top left",
        annotation={"font": {"size": 11, "color": POSITIVE}},
    )
    fig.add_vline(
        x=call_k,
        line={"color": NEGATIVE, "dash": "dash", "width": 1.2},
        annotation_text=f"CALL strike {call_k:.0f}",
        annotation_position="top right",
        annotation={"font": {"size": 11, "color": NEGATIVE}},
    )
    fig.add_vline(
        x=underlying,
        line={"color": NEUTRAL, "dash": "dot", "width": 1.0},
        annotation_text=f"reference {underlying:,.0f}",
        annotation_position="bottom right",
        annotation={"font": {"size": 11, "color": NEUTRAL}},
    )
    apply_layout(
        fig,
        f"{asset} short strangle at expiry, illustrative credit {premium:,.2f} {currency}",
        height=460,
    )
    fig.update_xaxes(title_text=f"{asset} at expiry ({currency})")
    fig.update_yaxes(title_text=f"PnL ({currency})")
    return fig


def short_leg_deltas(
    spot: np.ndarray,
    call_k: float,
    put_k: float,
) -> tuple[np.ndarray, np.ndarray]:
    def call_delta(strike: float) -> np.ndarray:
        scaled_vol = 0.6 / math.sqrt(365)
        d1 = np.log(spot / strike) / scaled_vol + 0.5 * scaled_vol
        return np.array([0.5 * (1.0 + math.erf(x / math.sqrt(2))) for x in d1])

    short_call_delta = -call_delta(call_k)
    short_put_delta = 1.0 - call_delta(put_k)
    return short_call_delta, short_put_delta


def panel_b_delta_drift(
    call_k: float,
    put_k: float,
    underlying: float,
    asset: str,
    currency: str,
) -> go.Figure:
    fig = go.Figure()
    moves = np.linspace(-0.05, 0.05, 200)
    spot = underlying * (1.0 + moves)

    short_call_delta, short_put_delta = short_leg_deltas(spot, call_k, put_k)
    portfolio_delta = short_call_delta + short_put_delta

    fig.add_trace(
        go.Scatter(
            x=spot,
            y=short_call_delta,
            mode="lines",
            name="short CALL leg delta",
            line={"color": NEGATIVE, "width": 1.4, "dash": "dot"},
        ),
    )
    fig.add_trace(
        go.Scatter(
            x=spot,
            y=short_put_delta,
            mode="lines",
            name="short PUT leg delta",
            line={"color": POSITIVE, "width": 1.4, "dash": "dot"},
        ),
    )
    fig.add_trace(
        go.Scatter(
            x=spot,
            y=portfolio_delta,
            mode="lines",
            name="portfolio delta (pre-hedge)",
            line={"color": PRIMARY, "width": 2.0},
        ),
    )
    fig.add_hline(y=0.5, line={"color": POSITIVE, "dash": "dash", "width": 1})
    fig.add_hline(y=-0.5, line={"color": NEGATIVE, "dash": "dash", "width": 1})
    fig.add_vline(
        x=underlying,
        line={"color": NEUTRAL, "dash": "dot", "width": 1.0},
        annotation_text=f"reference {underlying:,.0f}",
        annotation_position="top right",
        annotation={"font": {"size": 11, "color": NEUTRAL}},
    )
    apply_layout(
        fig,
        f"{asset} delta before hedging, one day to expiry, 60% IV",
        height=460,
    )
    fig.update_xaxes(title_text=f"{asset} reference price ({currency})")
    fig.update_yaxes(title_text="delta")
    return fig


def panel_c_hedge_threshold(
    call_k: float,
    put_k: float,
    underlying: float,
    asset: str,
    threshold: float = 0.5,
) -> go.Figure:
    fig = go.Figure()
    t = np.linspace(0, 150, 601)
    spot = underlying * (1 + 0.05 * np.sin(2 * np.pi * t / 100))
    call, put = short_leg_deltas(spot, call_k, put_k)
    pre_hedge = call + put
    hedge_marks_x: list[float] = []
    hedge_marks_y: list[float] = []
    hedge_offset = 0.0
    out = []

    for i, unhedged in enumerate(pre_hedge):
        delta = unhedged + hedge_offset
        if abs(delta) > threshold:
            hedge_marks_x.append(t[i])
            hedge_marks_y.append(delta)
            hedge_offset -= delta
            delta = 0.0
        out.append(delta)
    out = np.asarray(out)

    fig.add_trace(
        go.Scatter(
            x=t,
            y=pre_hedge,
            mode="lines",
            name="hypothetical drift (no hedge)",
            line={"color": NEUTRAL, "width": 1.0, "dash": "dot"},
        ),
    )
    fig.add_trace(
        go.Scatter(
            x=t,
            y=out,
            mode="lines",
            name="portfolio delta (with hedge)",
            line={"color": PRIMARY, "width": 1.6},
        ),
    )

    if hedge_marks_x:
        fig.add_trace(
            go.Scatter(
                x=hedge_marks_x,
                y=hedge_marks_y,
                mode="markers",
                name="hedge fired",
                marker={"symbol": "x", "size": 12, "color": "#eeeeee"},
            ),
        )
    fig.add_hline(y=threshold, line={"color": POSITIVE, "dash": "dash", "width": 1.2})
    fig.add_hline(y=-threshold, line={"color": NEGATIVE, "dash": "dash", "width": 1.2})
    fig.add_hline(y=0, line={"color": GRID, "width": 1})
    apply_layout(
        fig,
        f"Simulated {asset} delta, hedge when absolute delta exceeds {threshold}",
        height=460,
    )
    fig.update_xaxes(title_text="seconds since entry")
    fig.update_yaxes(title_text="portfolio delta")
    return fig


def panel_d_strike_picker(
    call_k: float,
    put_k: float,
    call_delta: float,
    put_delta: float,
) -> go.Figure:
    labels = [f"PUT {put_k:,.0f}", f"CALL {call_k:,.0f}"]
    fig = go.Figure()
    fig.add_bar(
        y=labels,
        x=[put_delta, call_delta],
        orientation="h",
        name="observed delta",
        marker_color=[POSITIVE, NEGATIVE],
        text=[f"{put_delta:.4f}", f"{call_delta:+.4f}"],
        textposition="outside",
    )
    fig.add_scatter(
        y=labels,
        x=[-0.20, 0.20],
        mode="markers",
        name="default target",
        marker={
            "symbol": "line-ns",
            "size": 34,
            "line": {"width": 3, "color": "white"},
        },
    )
    apply_layout(fig, "Selected strikes and venue deltas at discovery", height=360)
    bound = max(0.3, abs(put_delta) * 1.3, call_delta * 1.3)
    fig.update_xaxes(title_text="option delta", range=[-bound, bound])
    fig.update_yaxes(automargin=True)
    return fig


def render_panels(out: Path, venue: str, asset: str, currency: str) -> None:
    path = Path(os.environ.get("DN_LOG", f"/tmp/{venue.lower()}_dn.log"))  # noqa: S108
    call, put = parse_log(path, venue)
    call_k, call_delta, underlying = call
    put_k, put_delta, _ = put

    panels = {
        "panel_a_strangle_payoff.png": panel_a_strangle_payoff(
            call_k,
            put_k,
            underlying,
            asset,
            currency,
        ),
        "panel_b_delta_drift.png": panel_b_delta_drift(call_k, put_k, underlying, asset, currency),
        "panel_c_hedge_threshold.png": panel_c_hedge_threshold(call_k, put_k, underlying, asset),
        "panel_d_strike_picker.png": panel_d_strike_picker(call_k, put_k, call_delta, put_delta),
    }

    for name, fig in panels.items():
        fig.write_image(out / name)
        print(f"Wrote {out / name}")
