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

//! Joins executions with their commission reports, and the parts of a combo fill, as they arrive.
//! `fill_matcher/TRANSITIONS.md` lists what the matcher does with each, row by row.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    mem,
    sync::Arc,
    time::{Duration, Instant},
};

use ibapi::{
    contracts::{ComboLeg, LegAction, SecurityType},
    orders::{CommissionAndFeesReport, ExecutionData, Executions},
};

use super::{parse, spec_gap::warn_spec_gap};

/// An execution with its commission report, joined by `execution_id`; for a combo, the
/// combo-level execution with the fills of its legs.
///
/// Built by [`FillMatcher`].
#[derive(Clone, Debug)]
pub(super) struct Fill {
    /// The execution and its contract.
    pub(super) execution: ExecutionData,
    /// The execution's commission report. `None` when the matcher's rule says TWS sends none
    /// for this execution (see `parse::expects_commission_report`), or when the execution came
    /// from [`FillMatcher::take_expired`].
    pub(super) commission: Option<CommissionAndFeesReport>,
    /// For a combo fill ([`FillMatcher::add_combo`], or any combo in a reply given to
    /// [`FillMatcher::pair_executions`]), the fills of the combo's legs in the order they joined
    /// the combo fill: the order of their reports when the legs waited for them, and, for a
    /// combo in a reply that [`FillMatcher::add_combo`] did not announce, the order of their
    /// executions in the reply. Read [`Fill::combo_legs`] for which leg each is. Each leg has its
    /// own commission report.
    /// `execution` is then the combo-level
    /// execution: security type [`Spread`](SecurityType::Spread), the combo's
    /// quantity and net price, normally without a commission. When several revisions of a leg execution
    /// are available before assembly, only the latest contributes to this list. Empty for any
    /// other fill.
    pub(super) legs: Vec<Self>,
}

impl Fill {
    /// The combo legs of a combo fill, one per leg contract, sorted by contract id; empty for
    /// any other fill.
    ///
    /// The combo-level execution carries the per-exchange placeholder BAG contract without its
    /// legs, so these legs are what identify the combo. Each is derived from the leg executions
    /// of its contract in this fill alone, so a leg that more than one execution filled is
    /// still one leg:
    ///
    /// - **Ratio**: the leg's shares in this fill, summed over its executions, over the
    ///   combo-level execution's shares, rounded. TWS sizes each leg execution of a partial
    ///   fill to that fill (2 combos of a 1x2 fill the ratio-2 leg with 4), so a partial fill
    ///   gives the order's ratio. `0` when the combo-level execution reports no shares. For an
    ///   incomplete combo fill from [`Unpaired::fills`] it reflects only the leg shares that
    ///   arrived.
    /// - **Action**: [`Buy`](LegAction::Buy) for a leg executed on the combo execution's side,
    ///   [`Sell`](LegAction::Sell) for the other side. That is the leg's action as the combo
    ///   order lists it, whether the combo was bought or sold: a sold calendar whose order buys
    ///   the back month executes a sale of the back month, and that leg comes back as `Buy`.
    /// - **Exchange**: the leg contract's exchange as the leg's first execution in
    ///   [`legs`](Self::legs) reports it: the venue that executed the leg. For a combo routed
    ///   to one exchange (`CME`) that is the order's exchange; for a `SMART` combo it is the
    ///   venue of that fill (`PHLX` on one fill, `EDGX` on the next), while the order echo's
    ///   legs say `SMART`.
    /// - **Contract id**: the leg contract's. Other fields keep their defaults.
    ///
    /// The order echoes TWS sends (`open_orders`, `completed_orders`) list a combo's legs
    /// sorted by contract id, so the contract id, ratio and action of each leg compare with an
    /// echo's `contract.combo_legs` leg by leg; the exchange does only for a combo routed to
    /// one exchange (live, 14 ES combo fills on `CME` and 2 AAPL option verticals on `SMART`:
    /// 2026-11-24, server 223; `docs/wire-facts/orders.md#combo-bag-executions-and-commissions`).
    /// Every leg in those fills was a single execution; a leg split over several executions,
    /// and combos of more than two legs, were not seen live.
    pub(super) fn combo_legs(&self) -> Vec<ComboLeg> {
        let combo = &self.execution.execution;
        let mut legs: Vec<(ComboLeg, f64)> = Vec::new();
        for leg in &self.legs {
            let execution = &leg.execution;
            match legs
                .iter_mut()
                .find(|(known, _)| known.contract_id == execution.contract.contract_id)
            {
                Some((_, shares)) => *shares += execution.execution.shares,
                None => legs.push((
                    ComboLeg {
                        contract_id: execution.contract.contract_id,
                        action: if execution.execution.side == combo.side {
                            LegAction::Buy
                        } else {
                            LegAction::Sell
                        },
                        exchange: execution.contract.exchange.to_string(),
                        ..ComboLeg::default()
                    },
                    execution.execution.shares,
                )),
            }
        }
        let mut legs: Vec<ComboLeg> = legs
            .into_iter()
            .map(|(leg, shares)| ComboLeg {
                ratio: if combo.shares > 0.0 {
                    (shares / combo.shares).round() as i32
                } else {
                    0
                },
                ..leg
            })
            .collect();
        legs.sort_by_key(|leg| leg.contract_id);
        legs
    }
}

/// Executions and commission reports that found no partner, in arrival order, and combo fills
/// the matcher stopped waiting to complete.
///
/// Returned by [`FillMatcher::take_expired`] and [`FillMatcher::pair_executions`].
#[derive(Clone, Debug, Default)]
pub(super) struct Unpaired {
    /// Executions whose commission report did not arrive. From
    /// [`FillMatcher::pair_executions`], usually a fill so recent that TWS had not sent its
    /// report yet: a reply that lands between a live execution and its report lists the
    /// execution without one, and the report follows on the live stream after the reply's end
    /// (live 2026-11-24, paper TWS, server 223). Read the reply again, or wait for the report
    /// on the stream, before treating the commission as missing.
    pub(super) executions: Vec<ExecutionData>,
    /// Commission reports whose execution did not arrive.
    pub(super) reports: Vec<CommissionAndFeesReport>,
    /// Parts of combo fills ([`FillMatcher::add_combo`]) handed out incomplete: a combo fill
    /// with the legs that arrived, or, when the combo-level execution did not arrive, each leg
    /// fill on its own. Also a combo fill that a leg handed out here without its report
    /// completed, and a combo fill of a [`FillMatcher::pair_executions`] reply with a leg whose
    /// report the reply lacks; that leg has no commission.
    pub(super) fills: Vec<Fill>,
    /// Pending commission reports ([`is_pending`]) that
    /// [`FillMatcher::pair_executions`] met in the reply, in reply order. The matcher keeps
    /// nothing for them, so this is the only copy; see [`ReportMatch::Pending`]. Always empty
    /// from [`FillMatcher::take_expired`].
    pub(super) pending: Vec<CommissionAndFeesReport>,
}

/// What [`FillMatcher::push_report`] did with a commission report.
///
/// Each result is a row of the "Fill matcher" table in `fill_matcher/TRANSITIONS.md`.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub(super) enum ReportMatch {
    /// The execution was waiting; here is the joined fill. When the execution was the last
    /// missing part of a combo fill, the combo fill.
    Paired(Fill),
    /// The execution has not arrived; the matcher holds the report until it does or
    /// [`FillMatcher::take_expired`] returns it.
    Waiting,
    /// The report belongs to a held combo part ([`FillMatcher::add_combo`]); the matcher
    /// holds the part until the combo fill is complete or [`FillMatcher::take_expired`]
    /// returns it.
    ComboPending,
    /// The first report for an execution the matcher handed out without a commission, by
    /// [`FillMatcher::take_expired`] or because its rule expects no report. The matcher
    /// remembers that it has now seen a report for the execution.
    Late(CommissionAndFeesReport),
    /// The report's fee is exactly `-1.0` ([`is_pending`]).
    /// NautilusTrader users report that TWS sends this fee as a placeholder while it has not
    /// computed the fee, and the real report later; this project's recordings do not show one
    /// (see [Pending fees](FillMatcher#pending-fees)).
    ///
    /// The matcher keeps nothing and changes no state, so this is the only copy of the report
    /// (a reply returns it in [`Unpaired::pending`]). The real report pairs when it comes. If
    /// none comes, an execution already pushed waits for [`FillMatcher::take_expired`] as usual.
    /// On `order_update_stream` none comes: ibapi delivers only the first report of a live fill
    /// there, and a later one only to an `executions` request whose reply lists the fill.
    /// A real rebate of exactly 1.00 has the same fee. A caller that treats such a fee as real
    /// can keep the report with its execution id and attach it when the expiry hands that
    /// execution out, so the default delay of a 1.00 rebate is one the caller can override.
    Pending(CommissionAndFeesReport),
    /// A report for an execution that already has one: paired, or answered as `Late` before.
    /// Also a report for a superseded combo leg revision (which logs a spec gap when no report
    /// for that revision came before) or a second copy of a waiting report. The matcher does
    /// not keep it.
    Duplicate(CommissionAndFeesReport),
}

#[derive(Clone, Copy, Debug)]
enum Handout {
    Unreported { arrived: Instant },
    Reported,
    Superseded { reported: bool },
}

/// An in-progress combo fill and its announced leg ratios. Parts waiting for commission stay
/// in the matcher's execution queue. Their execution IDs share [`fill_key`].
#[derive(Debug)]
struct ComboParts {
    perm_id: i64,
    key: String,
    ratios: Arc<[(i32, f64)]>,
    execution: Option<(Fill, Instant)>,
    legs: Vec<(Fill, Instant)>,
    arrived: Instant,
}

impl ComboParts {
    /// Whether the combo-level execution has come and each leg has filled its quantity times
    /// its ratio.
    fn is_complete(&self, waiting: &[(ExecutionData, Instant)]) -> bool {
        let Some((combo, _)) = &self.execution else {
            return false;
        };
        let quantity = combo.execution.execution.shares;
        let latest = latest_leg_revisions(self.legs.iter().map(|(leg, _)| leg));
        let mut legs = self
            .legs
            .iter()
            .zip(latest.iter().copied())
            .filter(|(_, latest)| *latest)
            .map(|((leg, _), _)| &leg.execution);
        self.ratios.iter().all(|&(contract_id, ratio)| {
            let filled: f64 = legs
                .clone()
                .filter(|leg| leg.contract.contract_id == contract_id)
                .map(|leg| leg.execution.shares)
                .sum();
            filled >= quantity * ratio
        }) && !legs.any(|leg| {
            waiting
                .iter()
                .any(|(execution, _)| corrects_leg(execution, leg))
        })
    }

    fn fills(&self) -> impl Iterator<Item = &(Fill, Instant)> {
        self.execution.iter().chain(&self.legs)
    }

    fn into_fills(self, latest: Vec<bool>) -> Vec<Fill> {
        let legs = self
            .legs
            .into_iter()
            .zip(latest)
            .filter_map(|((leg, _), latest)| latest.then_some(leg))
            .collect();

        match self.execution {
            Some((combo, _)) => vec![Fill { legs, ..combo }],
            None => legs,
        }
    }
}

fn latest_leg_revisions<'a>(legs: impl ExactSizeIterator<Item = &'a Fill>) -> Vec<bool> {
    let mut latest = vec![true; legs.len()];
    let mut revisions = HashMap::new();

    for (index, leg) in legs.enumerate() {
        let Some((key, revision)) = leg_revision(&leg.execution) else {
            continue;
        };
        let (known_revision, known_index) = revisions.entry(key).or_insert((revision, index));
        if revision > *known_revision {
            latest[*known_index] = false;
            (*known_revision, *known_index) = (revision, index);
        } else if *known_index != index {
            latest[index] = false;
        }
    }
    latest
}

fn corrects_leg(new: &ExecutionData, old: &ExecutionData) -> bool {
    match (leg_revision(new), leg_revision(old)) {
        (Some((new_key, new_revision)), Some((old_key, old_revision))) => {
            new_key == old_key && new_revision > old_revision
        }
        _ => false,
    }
}

fn leg_revision(execution: &ExecutionData) -> Option<((i64, i32, &str), u64)> {
    if execution.contract.security_type == Some(SecurityType::Spread) {
        return None;
    }
    let (stem, suffix) = execution.execution.execution_id.rsplit_once('.')?;
    if !suffix.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    Some((
        (
            execution.execution.perm_id,
            execution.contract.contract_id,
            stem,
        ),
        suffix.parse().ok()?,
    ))
}

/// The part of an execution id that a combo-level execution shares with the leg executions of
/// the same fill: all but the last two dot-separated fields. TWS's ids have four fields
/// (`0000e1a7.6b0719db.02.01`), so the key is the first two (`0000e1a7.6b0719db`): the
/// combo-level execution and its legs differ only in the third field, and each fill of an order
/// gets a new second field. An id with three fields keys by its first field alone, and an id
/// with fewer than three fields is its own key, so it joins only an identical id. Callers also
/// require the same `perm_id`. See `docs/wire-facts/orders.md#combo-bag-executions-and-commissions`.
fn fill_key(execution_id: &str) -> &str {
    execution_id.rsplitn(3, '.').nth(2).unwrap_or(execution_id)
}

/// Joins each [`ExecutionData`] with its [`CommissionAndFeesReport`] as both arrive.
///
/// TWS sends an execution and its commission report as two messages that share only
/// `execution_id`, with other frames between them. Feed the matcher every `ExecutionData` and
/// `CommissionAndFeesReport` from `OrderUpdate`,
/// `PlaceOrder` or [`Executions`] items, in either order: it returns the
/// [`Fill`] once both halves are known. For a whole `executions`
/// reply, use [`pair_executions`](Self::pair_executions).
///
/// Some executions never get a report. The matcher returns those at once with no commission,
/// as its rule says ([`parse::expects_commission_report`]). For any other execution whose
/// report does not come, call [`take_expired`](Self::take_expired) periodically.
///
/// The matcher drops copies of executions it holds and copies whose `execution_id` remains in
/// its bounded handout memory. The same execution can arrive live on
/// `order_update_stream` and again in an
/// `executions` reply.
///
/// # Pending fees
///
/// A report whose fee is exactly `-1.0` ([`is_pending`]) is not paired.
/// A push answers [`ReportMatch::Pending`] with the report, and a reply returns it in
/// [`Unpaired::pending`]. The matcher keeps nothing, so that is the only copy. Users of
/// NautilusTrader report that TWS sends such a report while the fee is not computed and the real
/// report later, which pairs as usual. This crate has not recorded one on the wire. Recorded
/// behavior of one run (paper account, 2026-12-03, 27 executions: 25 read through rust-ibapi
/// and 2 through this adapter): no report had the fee `-1.0`, no execution got a second report,
/// and the first report was the real one every time. Reports came 0.9 ms to 1.34 s after their
/// execution, and an `executions` reply read right after a fill could lack the report that a
/// reply 10 s later carried.
///
/// ibapi delivers only the first commission report on `order_update_stream`. If it carries a
/// pending fee, [`take_expired`](Self::take_expired) returns the execution once the wait ends.
/// In an `executions` reply, a new execution with only a pending fee goes straight to
/// [`Unpaired::executions`].
///
/// A real rebate of exactly 1.00 has the same fee, so nothing tells it from a pending one. A
/// caller that treats a fee of exactly `-1.0` as real can keep the report with its execution id
/// and attach it when the expiry hands the execution out. That makes the 1.00-rebate limit a
/// default the caller can override.
///
/// # Combos
///
/// For each fill of a combo (BAG) order TWS sends one execution for the combo itself, with the
/// combo's quantity and net price and no commission report, then one execution per leg with
/// the leg's quantity and price, each with its own report. Tell the matcher the order's
/// `perm_id` and legs with [`add_combo`](Self::add_combo) before its executions arrive, and it
/// returns each combo fill as one [`Fill`] whose [`legs`](Fill::legs) hold the leg fills, once
/// every leg has filled the combo quantity times its ratio and has its report. A combo the
/// matcher was not told about comes as separate fills: the combo-level execution without a
/// commission, and each leg.
///
/// [`pair_executions`](Self::pair_executions) needs no `add_combo`: a reply holds the whole
/// fill, so it puts each leg (same `perm_id`, execution id differing from the combo-level
/// execution's only in the last two fields) into the combo fill. TWS normally reports
/// commissions only for the legs.
///
/// For a leg execution corrected before assembly, the highest numeric suffix of
/// `Execution::execution_id` supplies the quantity and
/// commission. A revision arriving after its combo was returned is a new input under its
/// own id. The matcher does not revise a fill it already returned.
///
/// # What it holds
///
/// - Executions waiting for their report, and reports that came before their execution, until
///   they pair or `take_expired` returns them. One `max_wait` bounds both: a report precedes
///   its execution by milliseconds when it does at all, and a repeated report never waits
///   (see below).
/// - The parts of combo fills that are not complete, until they complete or `take_expired`
///   returns them; `max_wait` counts from the first part's arrival.
/// - The legs of the last `memory` combos given to `add_combo`.
/// - The ids of the executions it processed for completed or expired fills, including
///   superseded combo leg revisions, the last `memory` of them
///   ([`DEFAULT_MEMORY`](Self::DEFAULT_MEMORY) by default), oldest dropped first. Another copy
///   of one of these executions is dropped. A report for one never waits: it is
///   [`ReportMatch::Late`] the first time for an execution handed out without a commission,
///   and [`ReportMatch::Duplicate`] after that and for a paired execution.
///
/// It is plain data: no I/O, no tasks, the same from sync and async code. Each method that
/// reads the clock has an `_at` twin that takes the time instead, for deterministic tests.
///
/// # State table
///
/// The "Fill matcher" section of `fill_matcher/TRANSITIONS.md` has what the matcher does with one
/// execution and its report, and with the parts of a combo, each row with its evidence. Tests
/// run every row through the matcher. A report for a superseded combo leg revision whose own
/// report never came logs a warning that starts with `spec gap:`.
#[derive(Debug)]
pub(super) struct FillMatcher {
    memory: usize,
    executions: Vec<(ExecutionData, Instant)>,
    reports: Vec<(CommissionAndFeesReport, Instant)>,
    handouts: HashMap<String, (u64, Handout)>,
    handout_order: VecDeque<(u64, String)>,
    handout_count: u64,
    combos: HashMap<i64, Arc<[(i32, f64)]>>,
    combo_order: VecDeque<i64>,
    combo_parts: Vec<ComboParts>,
}

impl Default for FillMatcher {
    fn default() -> Self {
        Self {
            memory: Self::DEFAULT_MEMORY,
            executions: Vec::new(),
            reports: Vec::new(),
            handouts: HashMap::new(),
            handout_order: VecDeque::new(),
            handout_count: 0,
            combos: HashMap::new(),
            combo_order: VecDeque::new(),
            combo_parts: Vec::new(),
        }
    }
}

impl FillMatcher {
    /// How many handed-out execution ids a matcher remembers.
    pub(super) const DEFAULT_MEMORY: usize = 10_000;

    /// Creates an empty matcher.
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Tells the matcher that order `perm_id` is a combo with these legs, so it returns each
    /// fill of the order as one combo [`Fill`] (see [Combos](Self#combos)). Call it before the
    /// order's executions arrive, with the legs of the open-order echo, which TWS sends before
    /// the first execution. An `executions` reply needs no call:
    /// [`pair_executions`](Self::pair_executions) assembles its combo fills from the
    /// executions alone. Only each leg's `contract_id` and `ratio` are used. Calling it again
    /// for the same `perm_id` replaces the legs.
    ///
    /// The matcher remembers the last `memory` combo announcements, the oldest
    /// dropped first. A combo fill keeps its leg ratios from its first execution until it
    /// completes or expires. With a memory of 0 this call has no effect.
    pub(super) fn add_combo(&mut self, perm_id: i64, legs: &[ComboLeg]) {
        if self.memory == 0 {
            return;
        }
        let ratios: Arc<[_]> = legs
            .iter()
            .map(|leg| (leg.contract_id, f64::from(leg.ratio)))
            .collect();

        for parts in self
            .combo_parts
            .iter_mut()
            .filter(|parts| parts.perm_id == perm_id)
        {
            parts.ratios = Arc::clone(&ratios);
        }

        if self.combos.insert(perm_id, ratios).is_none() {
            self.combo_order.push_back(perm_id);
            self.evict();
        }
    }

    /// Adds an execution. Returns the [`Fill`] when its report has already arrived, or when
    /// the rule expects no report (then with `commission: None`); otherwise holds the
    /// execution and returns `None`. Also returns `None`, and drops the execution, when the
    /// matcher still holds or remembers an execution with its `execution_id`. A part of
    /// a combo fill ([`add_combo`](Self::add_combo)) returns `None` until it completes the
    /// combo fill, then the combo fill.
    pub(super) fn push_execution(&mut self, execution: ExecutionData) -> Option<Fill> {
        self.push_execution_at(execution, Instant::now())
    }

    /// [`push_execution`](Self::push_execution) with the arrival time given rather than read
    /// from the clock.
    pub(super) fn push_execution_at(
        &mut self,
        execution: ExecutionData,
        now: Instant,
    ) -> Option<Fill> {
        let fill = self.pair_execution(execution, now)?;
        self.gather(fill, now, true)
    }

    fn pair_execution(&mut self, execution: ExecutionData, now: Instant) -> Option<Fill> {
        let execution_id = &execution.execution.execution_id;
        if self.handouts.contains_key(execution_id)
            || self
                .executions
                .iter()
                .any(|(held, _)| held.execution.execution_id == *execution_id)
            || self
                .combo_parts
                .iter()
                .flat_map(ComboParts::fills)
                .any(|(fill, _)| fill.execution.execution.execution_id == *execution_id)
        {
            return None;
        }

        if let Some(index) = self
            .reports
            .iter()
            .position(|(report, _)| report.execution_id == *execution_id)
        {
            let (report, _) = self.reports.remove(index);
            return Some(Fill {
                execution,
                commission: Some(report),
                legs: Vec::new(),
            });
        }

        if !parse::expects_commission_report(&execution) {
            return Some(Fill {
                execution,
                commission: None,
                legs: Vec::new(),
            });
        }
        self.wait_for_report(execution, now);
        None
    }

    /// Returns `fill` unless it is a part of a combo fill [`add_combo`](Self::add_combo)
    /// announced; then holds it with the other parts and returns the combo fill once complete.
    /// `arrived` is when the fill's execution arrived.
    fn gather(&mut self, fill: Fill, arrived: Instant, complete: bool) -> Option<Fill> {
        let Some(index) = self.track_combo(&fill.execution, arrived) else {
            self.remember_fill(&fill, arrived);
            return Some(fill);
        };
        let parts = &mut self.combo_parts[index];
        if fill.execution.contract.security_type == Some(SecurityType::Spread) {
            if parts.execution.is_some() {
                self.remember_fill(&fill, arrived);
                return Some(fill);
            }
            parts.execution = Some((fill, arrived));
        } else {
            parts.legs.push((fill, arrived));
        }

        if !complete || !parts.is_complete(&self.executions) {
            return None;
        }
        let parts = self.combo_parts.remove(index);
        self.finish_combo(parts).pop()
    }

    fn track_combo(&mut self, execution: &ExecutionData, arrived: Instant) -> Option<usize> {
        if let Some(index) = self.combo_parts_index(execution) {
            let parts = &mut self.combo_parts[index];
            parts.arrived = parts.arrived.min(arrived);
            return Some(index);
        }
        let perm_id = execution.execution.perm_id;
        let ratios = self.combos.get(&perm_id)?;
        self.combo_parts.push(ComboParts {
            perm_id,
            key: fill_key(&execution.execution.execution_id).to_string(),
            ratios: Arc::clone(ratios),
            execution: None,
            legs: Vec::new(),
            arrived,
        });
        Some(self.combo_parts.len() - 1)
    }

    fn combo_parts_index(&self, execution: &ExecutionData) -> Option<usize> {
        let key = fill_key(&execution.execution.execution_id);
        self.combo_parts
            .iter()
            .position(|parts| parts.perm_id == execution.execution.perm_id && parts.key == key)
    }

    /// Adds a commission report: pairs it with its waiting execution, recognizes it as late or
    /// repeated, or holds it until its execution arrives. A report whose fee is exactly `-1.0`
    /// is [`ReportMatch::Pending`] and changes nothing. See [`ReportMatch`].
    pub(super) fn push_report(&mut self, report: CommissionAndFeesReport) -> ReportMatch {
        self.push_report_at(report, Instant::now())
    }

    /// [`push_report`](Self::push_report) with the arrival time given rather than read from
    /// the clock.
    pub(super) fn push_report_at(
        &mut self,
        report: CommissionAndFeesReport,
        now: Instant,
    ) -> ReportMatch {
        self.pair_report(report, now, true)
    }

    fn pair_report(
        &mut self,
        report: CommissionAndFeesReport,
        now: Instant,
        complete: bool,
    ) -> ReportMatch {
        if is_pending(&report) {
            return ReportMatch::Pending(report);
        }

        if let Some(index) = self
            .executions
            .iter()
            .position(|(execution, _)| execution.execution.execution_id == report.execution_id)
        {
            let (execution, arrived) = self.executions.remove(index);
            let fill = Fill {
                execution,
                commission: Some(report),
                legs: Vec::new(),
            };
            return match self.gather(fill, arrived, complete) {
                Some(fill) => ReportMatch::Paired(fill),
                None => ReportMatch::ComboPending,
            };
        }

        if let Some((fill, _)) = self
            .combo_parts
            .iter_mut()
            .flat_map(|parts| parts.execution.iter_mut().chain(&mut parts.legs))
            .find(|(fill, _)| fill.execution.execution.execution_id == report.execution_id)
        {
            if fill.commission.is_some() {
                return ReportMatch::Duplicate(report);
            }
            fill.commission = Some(report);
            return ReportMatch::ComboPending;
        }

        if let Some((_, handout)) = self.handouts.get_mut(&report.execution_id) {
            match handout {
                Handout::Unreported { .. } => {
                    *handout = Handout::Reported;
                    return ReportMatch::Late(report);
                }
                Handout::Reported | Handout::Superseded { reported: true } => {}
                Handout::Superseded { reported: false } => {
                    *handout = Handout::Superseded { reported: true };
                    warn_spec_gap("fill matcher", &"superseded, no report", &"report");
                }
            }
            return ReportMatch::Duplicate(report);
        }

        if self
            .reports
            .iter()
            .any(|(waiting, _)| waiting.execution_id == report.execution_id)
        {
            return ReportMatch::Duplicate(report);
        }
        self.reports.push((report, now));
        ReportMatch::Waiting
    }

    /// Removes and returns the executions and reports that have waited at least `max_wait`
    /// for their partner, and the combo fills whose first part arrived at least `max_wait`
    /// ago, with the parts that came (in [`Unpaired::fills`]). A leg execution whose report
    /// has not come goes into its combo fill without a commission. The first report for
    /// an execution returned without a commission is [`ReportMatch::Late`] while its ID
    /// remains in `memory`.
    /// `Duration::ZERO` returns everything it holds.
    pub(super) fn take_expired(&mut self, max_wait: Duration) -> Unpaired {
        self.take_expired_at(max_wait, Instant::now())
    }

    /// [`take_expired`](Self::take_expired) as of `now` rather than the clock.
    pub(super) fn take_expired_at(&mut self, max_wait: Duration, now: Instant) -> Unpaired {
        let expired = |at: &Instant| now.saturating_duration_since(*at) >= max_wait;
        let mut expired_combos: HashMap<i64, HashSet<String>> = HashMap::new();

        for parts in &self.combo_parts {
            if expired(&parts.arrived) {
                expired_combos
                    .entry(parts.perm_id)
                    .or_default()
                    .insert(parts.key.clone());
            }
        }

        for (execution, at) in &self.executions {
            if expired(at) && self.is_combo_part(execution) {
                expired_combos
                    .entry(execution.execution.perm_id)
                    .or_default()
                    .insert(fill_key(&execution.execution.execution_id).to_string());
            }
        }
        let (executions, reports) = self.take_where(
            |execution, at| {
                expired(at)
                    || expired_combos
                        .get(&execution.execution.perm_id)
                        .is_some_and(|keys| {
                            keys.contains(fill_key(&execution.execution.execution_id))
                        })
            },
            |_, at| expired(at),
        );
        self.hand_out(executions, reports, |parts| expired(&parts.arrived))
    }

    /// Returns an execution that [`take_expired`](Self::take_expired) handed out to the
    /// matcher, to wait for its report again from its original arrival time, as if it had
    /// never been taken. For a consumer that took an execution to emit it without a
    /// commission and cannot emit it yet.
    ///
    /// Gives the execution back, unchanged, when the matcher has no record of handing it out
    /// without a report: a report for it has come since (as [`ReportMatch::Late`]; pair the
    /// two yourself), `memory` dropped the record, or the matcher never
    /// handed it out.
    ///
    /// A leg of a combo put back after the matcher handed it out with its combo waits alone
    /// while the combo is announced ([`add_combo`](Self::add_combo)) and the matcher still
    /// remembers the announcement: its report is [`ReportMatch::ComboPending`], and the next
    /// [`take_expired`](Self::take_expired) hands the leg out by itself, in [`Unpaired::fills`],
    /// with its fee. A leg of a combo assembled from a reply, or whose announcement
    /// `memory` dropped, is a plain execution: its report pairs it alone as
    /// [`ReportMatch::Paired`]. A caller that already emitted that leg as part of the combo
    /// fill must not emit it again.
    pub(super) fn put_back(&mut self, execution: ExecutionData) -> Option<ExecutionData> {
        let execution_id = &execution.execution.execution_id;
        let Some(&(_, Handout::Unreported { arrived })) = self.handouts.get(execution_id) else {
            return Some(execution);
        };
        self.handouts.remove(execution_id);
        self.wait_for_report(execution, arrived);
        None
    }

    fn wait_for_report(&mut self, execution: ExecutionData, arrived: Instant) {
        self.track_combo(&execution, arrived);
        let index = self.executions.partition_point(|(_, at)| *at <= arrived);
        self.executions.insert(index, (execution, arrived));
    }

    /// Pairs the executions and commission reports of an
    /// `executions` reply. Returns the fills, in the order their
    /// executions appear in the reply, and the executions and reports of the reply that found
    /// no partner. A report that comes after an execution the rule expects none for fills in
    /// that fill's commission; a repeated report is dropped. A first report for an execution
    /// the matcher handed out without one before the call is returned in
    /// [`Unpaired::reports`], after the reports that found no execution.
    ///
    /// Each combo fill is in the fills at its combo-level execution's place, with the leg
    /// fills of the reply in [`Fill::legs`]. A combo fill with a leg whose report the reply
    /// lacks is in [`Unpaired::fills`], that leg without a commission. A combo announced with
    /// [`add_combo`](Self::add_combo) completes by its legs' ratios instead, and is in
    /// [`Unpaired::fills`] when the reply introduces it and does not complete it. An
    /// incomplete live combo continues waiting for its missing parts or
    /// [`take_expired`](Self::take_expired).
    ///
    /// Pass the whole reply: read it with `collect_to_end_within`, which fails rather than
    /// return a partial reply, so an execution whose report was cut off never shows up as
    /// unpaired. While an execution stays in `memory`, the matcher drops its
    /// copies and classifies a later report as [`ReportMatch::Duplicate`] or, for the first
    /// report of an unpaired execution, [`ReportMatch::Late`].
    ///
    /// A pending report ([`is_pending`]) pairs with nothing and is
    /// returned in [`Unpaired::pending`]; its execution is paired by a real report in the reply
    /// or one already waiting, and otherwise comes back in [`Unpaired::executions`].
    ///
    /// A reply item can pair with an execution or report already waiting from a live stream.
    /// A copy of a waiting item leaves the original waiting for its counterpart. An unpaired
    /// execution is most often a fill whose report TWS has not sent yet. See
    /// [`Unpaired::executions`].
    pub(super) fn pair_executions(
        &mut self,
        rows: impl IntoIterator<Item = Executions>,
    ) -> (Vec<Fill>, Unpaired) {
        let now = Instant::now();
        let held: HashSet<String> = self
            .executions
            .iter()
            .map(|(execution, _)| execution.execution.execution_id.clone())
            .collect();
        let mut live_combos: HashMap<i64, HashSet<String>> = HashMap::new();
        for parts in &self.combo_parts {
            live_combos
                .entry(parts.perm_id)
                .or_default()
                .insert(parts.key.clone());
        }

        for (execution, _) in &self.executions {
            let perm_id = execution.execution.perm_id;
            if self.combos.contains_key(&perm_id) {
                live_combos
                    .entry(perm_id)
                    .or_default()
                    .insert(fill_key(&execution.execution.execution_id).to_string());
            }
        }
        let was_live_combo = |perm_id, key: &str| {
            live_combos
                .get(&perm_id)
                .is_some_and(|keys| keys.contains(key))
        };
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut report_ids: HashSet<String> = HashSet::new();
        let mut combo_report_ids: HashSet<String> = HashSet::new();
        let mut fills: Vec<Fill> = Vec::new();
        let mut late: Vec<CommissionAndFeesReport> = Vec::new();
        let mut pending: Vec<CommissionAndFeesReport> = Vec::new();

        for row in rows {
            match row {
                Executions::ExecutionData(execution) => {
                    let position = positions.len();
                    positions
                        .entry(execution.execution.execution_id.clone())
                        .or_insert(position);

                    if let Some(fill) = self.pair_execution(execution, now) {
                        fills.extend(self.gather(fill, now, false));
                    }
                }
                Executions::CommissionAndFeesReport(report) => {
                    let execution_id = report.execution_id.clone();
                    match self.pair_report(report, now, false) {
                        ReportMatch::Paired(fill) => fills.push(fill),
                        ReportMatch::Late(report) => match fills.iter_mut().find(|fill| {
                            fill.execution.execution.execution_id == report.execution_id
                        }) {
                            Some(fill) => fill.commission = Some(report),
                            None => late.push(report),
                        },
                        ReportMatch::Waiting => {
                            report_ids.insert(execution_id);
                        }
                        ReportMatch::ComboPending => {
                            combo_report_ids.insert(execution_id);
                        }
                        ReportMatch::Pending(report) => pending.push(report),
                        ReportMatch::Duplicate(_) => {}
                    }
                }
            }
        }
        // A later row can supersede a leg that already satisfies its ratio
        let (completed, kept): (Vec<_>, Vec<_>) = mem::take(&mut self.combo_parts)
            .into_iter()
            .partition(|parts| {
                parts.fills().any(|(fill, _)| {
                    let execution_id = &fill.execution.execution.execution_id;
                    positions.contains_key(execution_id) || combo_report_ids.contains(execution_id)
                }) && parts.is_complete(&self.executions)
            });
        self.combo_parts = kept;

        for parts in completed {
            fills.extend(self.finish_combo(parts));
        }
        fills.sort_by_key(|fill| {
            positions
                .get(&fill.execution.execution.execution_id)
                .copied()
                .unwrap_or(usize::MAX)
        });
        let (executions, reports) = self.take_where(
            |execution, _| {
                let execution_id = &execution.execution.execution_id;
                positions.contains_key(execution_id)
                    && !held.contains(execution_id)
                    && !was_live_combo(execution.execution.perm_id, fill_key(execution_id))
            },
            |report, _| report_ids.contains(&report.execution_id),
        );
        let mut unpaired = self.hand_out(executions, reports, |parts| {
            !was_live_combo(parts.perm_id, &parts.key)
                && parts
                    .fills()
                    .any(|(fill, _)| positions.contains_key(&fill.execution.execution.execution_id))
        });
        unpaired.reports.extend(late);
        unpaired.pending = pending;
        let fills = self.attach_legs(fills, &mut unpaired, &positions);
        (fills, unpaired)
    }

    /// Puts each leg fill of a reply into the combo fill of its combo-level execution, for the
    /// combos [`add_combo`](Self::add_combo) did not announce: a leg is an execution of another
    /// security type with the combo-level execution's `perm_id` and [`fill_key`]. A leg from
    /// `unpaired.executions` joins without a commission and moves its combo fill to
    /// `unpaired.fills` if that revision is effective. Legs keep their order in the reply
    /// (`positions`).
    fn attach_legs(
        &mut self,
        fills: Vec<Fill>,
        unpaired: &mut Unpaired,
        positions: &HashMap<String, usize>,
    ) -> Vec<Fill> {
        let part_of = |execution: &ExecutionData| {
            (
                execution.execution.perm_id,
                fill_key(&execution.execution.execution_id).to_string(),
            )
        };
        let combo_keys: HashSet<(i64, String)> = fills
            .iter()
            .map(|fill| &fill.execution)
            .filter(|execution| {
                execution.contract.security_type == Some(SecurityType::Spread)
                    && !self.combos.contains_key(&execution.execution.perm_id)
            })
            .map(part_of)
            .collect();

        if combo_keys.is_empty() {
            return fills;
        }
        let is_leg = |execution: &ExecutionData| {
            execution.contract.security_type != Some(SecurityType::Spread)
                && combo_keys.contains(&part_of(execution))
        };

        let mut legs: HashMap<(i64, String), Vec<Fill>> = HashMap::new();
        let mut incomplete = HashSet::new();
        let mut kept = Vec::with_capacity(fills.len());
        for fill in fills {
            if is_leg(&fill.execution) {
                legs.entry(part_of(&fill.execution)).or_default().push(fill);
            } else {
                kept.push(fill);
            }
        }

        for execution in mem::take(&mut unpaired.executions) {
            if !is_leg(&execution) {
                unpaired.executions.push(execution);
                continue;
            }
            let key = part_of(&execution);
            incomplete.insert(execution.execution.execution_id.clone());
            legs.entry(key).or_default().push(Fill {
                execution,
                commission: None,
                legs: Vec::new(),
            });
        }

        let waiting_revisions = self.take_waiting_leg_revisions(&legs, |execution| {
            is_leg(execution) && positions.contains_key(&execution.execution.execution_id)
        });

        for (execution, arrived) in waiting_revisions {
            let execution_id = execution.execution.execution_id.clone();
            incomplete.insert(execution_id.clone());
            self.remember(execution_id, Handout::Unreported { arrived });
            legs.entry(part_of(&execution)).or_default().push(Fill {
                execution,
                commission: None,
                legs: Vec::new(),
            });
        }

        let mut assembled = Vec::with_capacity(kept.len());
        for mut fill in kept {
            if fill.execution.contract.security_type == Some(SecurityType::Spread)
                && fill.legs.is_empty()
            {
                let key = part_of(&fill.execution);
                if let Some(mut found) = legs.remove(&key) {
                    found.sort_by_key(|leg| {
                        positions
                            .get(&leg.execution.execution.execution_id)
                            .copied()
                            .unwrap_or(usize::MAX)
                    });
                    let latest = latest_leg_revisions(found.iter());
                    for (leg, latest) in found.into_iter().zip(latest) {
                        if latest {
                            fill.legs.push(leg);
                        } else {
                            let reported = leg.commission.is_some();
                            self.remember(
                                leg.execution.execution.execution_id,
                                Handout::Superseded { reported },
                            );
                        }
                    }
                }

                if fill
                    .legs
                    .iter()
                    .any(|leg| incomplete.contains(&leg.execution.execution.execution_id))
                {
                    unpaired.fills.push(fill);
                    continue;
                }
            }
            assembled.push(fill);
        }
        assembled
    }

    fn take_waiting_leg_revisions(
        &mut self,
        reply_legs: &HashMap<(i64, String), Vec<Fill>>,
        reply_names: impl Fn(&ExecutionData) -> bool,
    ) -> Vec<(ExecutionData, Instant)> {
        let waiting = self.executions.iter().map(|(execution, _)| execution);
        let reply_revisions: HashMap<_, _> = waiting
            .clone()
            .filter(|execution| reply_names(execution))
            .chain(reply_legs.values().flatten().map(|leg| &leg.execution))
            .filter_map(leg_revision)
            .collect();
        let corrected: HashSet<_> = waiting
            .clone()
            .filter_map(leg_revision)
            .filter_map(|(key, revision)| {
                reply_revisions
                    .get(&key)
                    .is_some_and(|&reply_revision| reply_revision != revision)
                    .then_some(key)
            })
            .collect();
        let revision_ids: HashSet<_> = waiting
            .filter(|execution| {
                leg_revision(execution).is_some_and(|(key, _)| corrected.contains(&key))
            })
            .map(|execution| execution.execution.execution_id.clone())
            .collect();
        self.executions
            .extract_if(.., |(execution, _)| {
                revision_ids.contains(&execution.execution.execution_id)
            })
            .collect()
    }

    fn take_where(
        &mut self,
        mut take_execution: impl FnMut(&ExecutionData, &Instant) -> bool,
        mut take_report: impl FnMut(&CommissionAndFeesReport, &Instant) -> bool,
    ) -> (Vec<(ExecutionData, Instant)>, Vec<CommissionAndFeesReport>) {
        let (taken, kept): (Vec<_>, Vec<_>) = mem::take(&mut self.executions)
            .into_iter()
            .partition(|(execution, at)| take_execution(execution, at));
        self.executions = kept;
        let (taken_reports, kept_reports): (Vec<_>, Vec<_>) = mem::take(&mut self.reports)
            .into_iter()
            .partition(|(report, at)| take_report(report, at));
        self.reports = kept_reports;

        (
            taken,
            taken_reports
                .into_iter()
                .map(|(report, _)| report)
                .collect(),
        )
    }

    /// Builds the [`Unpaired`] for executions and reports [`take_where`](Self::take_where)
    /// took: puts each combo leg execution into its combo fill without a commission, then
    /// hands out the combo fills `give_up` selects.
    fn hand_out(
        &mut self,
        executions: Vec<(ExecutionData, Instant)>,
        reports: Vec<CommissionAndFeesReport>,
        mut give_up: impl FnMut(&ComboParts) -> bool,
    ) -> Unpaired {
        let mut unpaired = Unpaired {
            reports,
            ..Default::default()
        };

        for (execution, arrived) in executions {
            if self.is_combo_part(&execution) {
                let fill = Fill {
                    execution,
                    commission: None,
                    legs: Vec::new(),
                };
                unpaired.fills.extend(self.gather(fill, arrived, false));
            } else {
                self.remember(
                    execution.execution.execution_id.clone(),
                    Handout::Unreported { arrived },
                );
                unpaired.executions.push(execution);
            }
        }
        let (given_up, kept): (Vec<_>, Vec<_>) = mem::take(&mut self.combo_parts)
            .into_iter()
            .partition(|parts| give_up(parts));
        self.combo_parts = kept;

        for parts in given_up {
            unpaired.fills.extend(self.finish_combo(parts));
        }
        unpaired
    }

    fn is_combo_part(&self, execution: &ExecutionData) -> bool {
        self.combos.contains_key(&execution.execution.perm_id)
            || self.combo_parts_index(execution).is_some()
    }

    fn finish_combo(&mut self, parts: ComboParts) -> Vec<Fill> {
        let superseded: Vec<_> = self
            .executions
            .extract_if(.., |(execution, _)| {
                parts
                    .legs
                    .iter()
                    .any(|(leg, _)| corrects_leg(&leg.execution, execution))
            })
            .collect();

        for (execution, _) in superseded {
            self.remember(
                execution.execution.execution_id,
                Handout::Superseded { reported: false },
            );
        }

        if let Some((fill, arrived)) = &parts.execution {
            self.remember_fill(fill, *arrived);
        }
        let latest = latest_leg_revisions(parts.legs.iter().map(|(leg, _)| leg));
        for ((leg, arrived), latest) in parts.legs.iter().zip(&latest) {
            if *latest {
                self.remember_fill(leg, *arrived);
            } else {
                let reported = leg.commission.is_some();
                self.remember(
                    leg.execution.execution.execution_id.clone(),
                    Handout::Superseded { reported },
                );
            }
        }
        parts.into_fills(latest)
    }

    fn remember_fill(&mut self, fill: &Fill, arrived: Instant) {
        let handout = if fill.commission.is_some() {
            Handout::Reported
        } else {
            Handout::Unreported { arrived }
        };
        self.remember(fill.execution.execution.execution_id.clone(), handout);
    }

    fn remember(&mut self, execution_id: String, handout: Handout) {
        if self.memory == 0 {
            return;
        }
        self.handout_count += 1;
        let sequence = self.handout_count;
        self.handout_order
            .push_back((sequence, execution_id.clone()));
        self.handouts.insert(execution_id, (sequence, handout));
        self.evict();
    }

    fn evict(&mut self) {
        while self.combo_order.len() > self.memory {
            if let Some(perm_id) = self.combo_order.pop_front() {
                self.combos.remove(&perm_id);
            }
        }

        while self.handouts.len() > self.memory {
            let Some((sequence, execution_id)) = self.handout_order.pop_front() else {
                break;
            };

            if self
                .handouts
                .get(&execution_id)
                .is_some_and(|(current, _)| *current == sequence)
            {
                self.handouts.remove(&execution_id);
            }
        }

        if self.handout_order.len() > self.memory.saturating_mul(2) {
            let handouts = &self.handouts;
            self.handout_order.retain(|(sequence, execution_id)| {
                handouts
                    .get(execution_id)
                    .is_some_and(|(current, _)| current == sequence)
            });
        }
    }
}

/// Whether the fee is the placeholder for a fee TWS has not computed yet: exactly `-1.0`.
///
/// Users of NautilusTrader report that TWS sends such a report first and the real report later;
/// no recording shows one. [`FillMatcher`] does not pair a pending report (see
/// [`ReportMatch::Pending`]). A real rebate of exactly 1.00 has the same fee, so it reads as
/// pending too.
///
/// The adapter keeps its own check: upstream ibapi has no such method.
pub(super) fn is_pending(report: &CommissionAndFeesReport) -> bool {
    report.commission_and_fees.to_bits() == (-1.0_f64).to_bits()
}

#[cfg(test)]
mod table_tests;
#[cfg(test)]
mod tests;
