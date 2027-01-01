# Detect NVDA News Bursts (GridNews)

Find the moments when Nvidia news arrives much faster than usual, and measure how the price moves around
them. You download two weeks of [GridNews](../integrations/gridnews.md) headlines, replay them in a
backtest, then run the same detector on the live stream. Prices come from the `NVDA-PERP` perpetual on
[Lighter](../integrations/lighter.md), which trades around the clock.

The [complete program][python-program] places no orders.

## Why a simple count is not enough

Nvidia is in the news all day, so a fixed limit such as "eight headlines in 15 minutes" also flags
ordinary busy hours. Three things inflate the count:

- **Time of day**: The busiest hour has over three times as much news as the quietest.
- **Market roundups**: More than half of the items also cover other symbols.
- **Copies**: A quarter of the items about Nvidia alone repeat an earlier headline.

The detector compares each 15 minutes with the three hours before it. It counts only articles about Nvidia
alone, and skips recent repeats.

## Prerequisites

- A [GridNews API key](../integrations/gridnews.md#connect). The download needs Query API access with at
  least 14 days of history, and the live step also needs Stream API access. Compare the
  [GridNews plans](https://www.gridnews.io/pricing?ref=nautilus).
- Access to Lighter Mainnet. Its public market data needs no account or key.
- A NautilusTrader release after 2.0.0rc12, installed with `uv pip install -U --pre nautilus_trader`. If that
  command selects 2.0.0rc12, install a
  [development wheel](../getting_started/installation.md#development-wheels) dated 20270101 or later, or
  [build from source](../getting_started/installation.md#from-source).

With the package installed, download the [program][python-program] and run the first two steps:

```bash
python nvda_news_burst.py download
python nvda_news_burst.py backtest
```

In a source checkout, run them from the repository root:

```bash
uv run --project python --no-sync python examples/live/gridnews/nvda_news_burst.py download
uv run --project python --no-sync python examples/live/gridnews/nvda_news_burst.py backtest
```

The download reads `GRIDNEWS_API_KEY`, or prompts for the key without showing what you type. It takes
about a minute, and the backtest takes a few seconds. The backtest output starts like this, with price
moves in basis points (bps):

```text
Burst (UTC)       News  Expected    -15m     +1m     +5m    +15m
2026-12-18 10:40     8       2.2   +14.8    +4.5    -8.3   -29.2
2026-12-18 11:42    11       3.5    +9.1    +6.8   +16.0   +51.8
2026-12-21 02:06     8       1.7   +26.8    +5.6   +41.2   +48.9
```

Your dates and values will differ, because the program always loads the last two weeks.

## 1. Download the history

`HistoryDownloader` requests the news and Lighter's one-minute bars. When both requests finish, the
program saves the data to `nvda_news_burst_catalog` in the current directory. To download again, move or
delete that directory first.

The two weeks shown here took about 8,000 news items and 80 requests. They include the year-end holidays,
so expect more in other weeks. Check the key's daily budgets with `GET /api/query/usage`.

### Replay news when it became available

A backtest delivers each item at its `ts_init`, which for downloaded news is the time of your download.
`with_catalog_time` replaces it with `cataloged_at`, the time GridNews stored the item. It also drops
items marked `withheld`, which the live stream never sends.

:::warning[Do not replay news at its publication time]
In this data, half of the items reached the catalog more than three minutes after publication, and one in
ten took over half an hour. A backtest that uses `published_at` reacts to news that you could not have
received yet.
:::

## 2. Detect a burst

Each new headline triggers one check:

```python
recent, expected = count_headlines(self.first_seen.values(), now)
if recent >= MIN_HEADLINES and recent >= MIN_RATIO * expected:
    self.record_burst(Burst(now, recent, expected, data.data.title))
```

`recent` counts the last 15 minutes. `expected` is the average count per 15 minutes over the three hours
before that. A burst needs at least 8 headlines and three times the expected count. After a burst, the
detector waits an hour before it can flag another.

Two kinds of item do not count:

- **Repeats**: The same headline counts again only after 195 minutes, the length of both periods together.
- **Press releases**: The stream can send them, but this download contained none. Counting them would make a
  burst easier to trigger live than in the backtest.

In the backtest, the detector ignores bursts in its first 195 minutes, until it has seen enough news to fill
both periods. The live run loads recent news instead.

## 3. Check one burst

The second burst in the output comes at 11:42 UTC on 18 December:

| Step                     | Value                                      |
| ------------------------ | ------------------------------------------ |
| Headlines, last 15 min   | 11                                         |
| Headlines, 3 hours prior | 42                                         |
| Expected in 15 min       | 42 x 15 / 180 = 3.5                        |
| Ratio                    | 11 / 3.5 = 3.1, so this is a burst         |
| Price at the burst       | 136.013 USDC                               |
| Price 15 min later       | 136.718 USDC                               |
| Move                     | 136.718 / 136.013 - 1 = 0.52%, or 51.8 bps |

This burst is flagged late. The count was high enough from 11:32, but the detector was still waiting after
the 10:40 burst, so the moves are measured from about ten minutes in.

Each price is the last one-minute close at that time. The detector also measures the 15 minutes before
the burst, which shows whether the price was already moving when the news arrived.

![NVDA price above the headline count and burst threshold on 18 December 2026](./assets/nvda_news_burst_gridnews/panel_a_bursts_and_price.png)

**Figure 1.** Price and headline count around the first two bursts. The dotted line is the count needed
for a burst. The detector ignores the times when the count passes the line during the one-hour wait after
each burst. The largest count of the day, near 13:40, is not a burst because the busy hours before it had
raised the line.

## 4. Compare the results

The backtest finds 14 bursts. Its last lines compare the median size of the move, in either direction,
with a typical one. The comparison leaves out any burst without all four moves, such as one near the end of
the data. The typical move covers the weekday minutes with prices, in the hours of the day that had the
remaining bursts:

| Median move, in bps | 15 min before | 1 min after | 5 min after | 15 min after |
| ------------------- | ------------: | ----------: | ----------: | -----------: |
| Around bursts       |          15.4 |         4.6 |        10.0 |         20.2 |
| Typical             |          12.5 |         3.1 |         7.2 |         12.5 |

- **Prices move more after a burst**: The median 15-minute move is 1.6 times the typical one.
- **The direction varies**: After 15 minutes, the price is higher for seven bursts and lower for seven.
- **Some moves come first**: Before the burst at 17:08 on 22 December, the price had already fallen 84.8
  bps. A headline can report a move that has already happened.

:::note
Fourteen bursts over a holiday period are too few to prove an effect, and the thresholds were chosen with
this data in view. Test them on weeks that you have not looked at before you rely on them.
:::

## 5. Go live

Run the same detector on streamed news:

```bash
python nvda_news_burst.py live
```

In a source checkout:

```bash
uv run --project python --no-sync python examples/live/gridnews/nvda_news_burst.py live
```

The detector subscribes to the stream, then requests the last day of news. GridNews selects history by
publication time, so a full day is needed to include items that reached the catalog late. The detector is
ready as soon as that history arrives:

```text
2027-01-01T02:23:50.790743642Z [INFO] TESTER-001.NewsBurstDetector: Ready with 2 recent headlines
```

An item that arrives both ways has the same headline, so it counts once. An item that GridNews sends after
the request but before it confirms the subscription can be missed.

When a burst arrives, the detector logs its headline count, then logs the price moves 16 minutes later. The
extra minute is for Lighter, which sends each bar only after the next one opens. The log can leave out the
move before a burst that comes in the first 15 minutes after startup.

The backtest found bursts on six of its ten weekdays, so the first can take more than a day. To see one
sooner, lower `MIN_HEADLINES` and `MIN_RATIO`. Press Ctrl+C to stop.

## Know the limits

- **Modeled arrival**: `cataloged_at` approximates when a live subscriber receives an item. The download
  holds each item as GridNews returns it now, so a headline or symbol that changed later is replayed in its
  changed form.
- **One-minute prices**: Each price can be up to a minute old. A move can therefore include part of one that
  began before the burst, and the 1-minute move can cover as little as a second after it.
- **Quiet markets**: Lighter sends a live bar only when a later minute trades. If no trade follows for more
  than a minute, the live log can leave out a move that the backtest measures.
- **Reconnects**: After a dropped connection, the missed items arrive together and count from that moment, so
  they can trigger a burst.
- **Similar headlines**: Two outlets that word the same story differently count as two headlines.

## Regenerate the chart

In a source checkout with Chrome installed, run the renderer from the directory that holds
`nvda_news_burst_catalog`. From the repository root:

```bash
uv run --project python --no-sync --with plotly --with kaleido \
    python docs/tutorials/assets/nvda_news_burst_gridnews/render_panels.py
```

It plots the hours around the first burst in your data.

## Adapt the detector

- **Another stock**: Set `SYMBOL` to a GridNews symbol and `BAR_TYPE` to a market that Lighter lists. Then
  tune `MIN_HEADLINES` to that company's news volume.
- **A longer period**: Raise `HISTORY`, up to the history that your plan includes. Raise `NEWS_LIMIT` too if
  the download reports that it reached the limit.
- **A trading signal**: Change the detector to a [strategy](../concepts/strategies.md), submit orders from
  `record_burst`, and add a fill model and fees to the backtest.

[python-program]: https://github.com/nautechsystems/nautilus_trader/blob/develop/examples/live/gridnews/nvda_news_burst.py
