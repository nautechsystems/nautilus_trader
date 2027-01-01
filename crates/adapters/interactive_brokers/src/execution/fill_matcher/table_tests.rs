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

//! The tables of `FillMatcher` in `TRANSITIONS.md`.
//!
//! The first table is one execution and its report, with no combo: every state of the id and every
//! event is one row, and the test runs each pair through the real matcher. The second table is
//! combo executions: sequences of arrivals on a real combo (the combo-level execution and two
//! legs), each with what every call returns and where every id ends. Results are compared as text
//! that names the returned fills, their legs, their commissions and the `Unpaired` bucket of each
//! id, so a wrong id, fee or bucket fails.

use ibapi::{
    contracts::{ComboLeg, Contract, SecurityType},
    orders::{Execution, OptionExerciseType},
};
use rstest::rstest;

use super::{
    super::{spec_evidence, spec_gap::take_gaps},
    tests::with_memory,
    *,
};

const TRANSITIONS: &str = include_str!("TRANSITIONS.md");

const MAX_WAIT: Duration = Duration::from_secs(5);
const MEMORY: usize = 8;
const PERM: i64 = 1_290_491_156;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Plain,
    Combo,
    Leg1,
    Leg2,
    Revision,
}

const IDS: [Id; 5] = [Id::Plain, Id::Combo, Id::Leg1, Id::Leg2, Id::Revision];

impl Id {
    fn raw(self) -> &'static str {
        match self {
            Self::Plain => "0000e1a7.0001.01",
            Self::Combo => "0000e1a7.6b0717ad.01.01",
            Self::Leg1 => "0000e1a7.6b0717ad.02.01",
            Self::Leg2 => "0000e1a7.6b0717ad.03.01",
            Self::Revision => "0000e1a7.6b0717ad.02.02",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Plain => "e1",
            Self::Combo => "combo",
            Self::Leg1 => "leg 1",
            Self::Leg2 => "leg 2",
            Self::Revision => "leg 1 revision",
        }
    }

    fn fee(self) -> f64 {
        match self {
            Self::Plain => 1.25,
            Self::Combo => 0.5,
            Self::Leg1 => 2.0,
            Self::Leg2 => 3.0,
            Self::Revision => 2.5,
        }
    }

    fn contract_id(self) -> i32 {
        match self {
            Self::Plain | Self::Leg1 | Self::Revision => 100,
            Self::Leg2 => 200,
            Self::Combo => 300,
        }
    }

    fn of(execution_id: &str) -> Self {
        *IDS.iter()
            .find(|id| id.raw() == execution_id)
            .unwrap_or_else(|| panic!("unknown execution id {execution_id}"))
    }
}

fn data(id: Id, bare: bool) -> ExecutionData {
    ExecutionData {
        contract: Contract {
            contract_id: id.contract_id(),
            security_type: (id == Id::Combo).then_some(SecurityType::Spread),
            ..Default::default()
        },
        execution: Execution {
            execution_id: id.raw().to_string(),
            perm_id: if id == Id::Plain { 0 } else { PERM },
            shares: 1.0,
            option_exercise_type: if bare {
                OptionExerciseType::Exercise
            } else {
                OptionExerciseType::None
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

fn report(id: Id) -> CommissionAndFeesReport {
    CommissionAndFeesReport {
        execution_id: id.raw().to_string(),
        commission_and_fees: id.fee(),
        ..Default::default()
    }
}

fn pending(id: Id) -> CommissionAndFeesReport {
    CommissionAndFeesReport {
        commission_and_fees: -1.0,
        ..report(id)
    }
}

fn checked_report(report: &CommissionAndFeesReport, id: Id) {
    assert_eq!(
        report.execution_id,
        id.raw(),
        "the returned report's execution id"
    );
    assert_eq!(
        report.commission_and_fees,
        id.fee(),
        "the returned report's fee"
    );
}

/// A fill as text: the execution's name, `+fee` when it carries its own report, and the legs.
fn shape(fill: &Fill) -> String {
    let id = Id::of(&fill.execution.execution.execution_id);
    let fee = match &fill.commission {
        Some(report) => {
            checked_report(report, id);
            " +fee"
        }
        None => "",
    };
    let legs = if fill.legs.is_empty() {
        String::new()
    } else {
        format!(
            " [{}]",
            fill.legs.iter().map(shape).collect::<Vec<_>>().join(", ")
        )
    };
    format!("{}{fee}{legs}", id.name())
}

fn names(ids: impl Iterator<Item = Id>) -> String {
    ids.map(Id::name).collect::<Vec<_>>().join(", ")
}

fn fills_text(fills: &[Fill]) -> String {
    fills.iter().map(shape).collect::<Vec<_>>().join(", ")
}

fn unpaired_parts(unpaired: &Unpaired) -> Vec<String> {
    let mut parts = Vec::new();

    if !unpaired.executions.is_empty() {
        let ids = unpaired
            .executions
            .iter()
            .map(|execution| Id::of(&execution.execution.execution_id));
        parts.push(format!("unpaired executions: {}", names(ids)));
    }

    if !unpaired.reports.is_empty() {
        let ids = unpaired
            .reports
            .iter()
            .map(|report| Id::of(&report.execution_id));
        parts.push(format!("unpaired reports: {}", names(ids)));
    }

    if !unpaired.fills.is_empty() {
        parts.push(format!("unpaired fills: {}", fills_text(&unpaired.fills)));
    }

    if !unpaired.pending.is_empty() {
        for report in &unpaired.pending {
            assert_eq!(report.commission_and_fees, -1.0, "a pending report's fee");
        }
        let ids = unpaired
            .pending
            .iter()
            .map(|report| Id::of(&report.execution_id));
        parts.push(format!("pending reports: {}", names(ids)));
    }
    parts
}

fn or_nothing(parts: &[String]) -> String {
    if parts.is_empty() {
        "nothing".to_string()
    } else {
        parts.join("; ")
    }
}

fn execution_text(fill: Option<Fill>) -> String {
    fill.map_or("nothing".to_string(), |fill| {
        format!("fill {}", shape(&fill))
    })
}

fn report_text(result: ReportMatch, id: Id) -> String {
    match result {
        ReportMatch::Paired(fill) => format!("Paired: {}", shape(&fill)),
        ReportMatch::Pending(report) => {
            assert_eq!(
                report.execution_id,
                id.raw(),
                "the pending report's execution id"
            );
            assert_eq!(report.commission_and_fees, -1.0, "the pending report's fee");
            "Pending".to_string()
        }
        ReportMatch::Waiting => "Waiting".to_string(),
        ReportMatch::ComboPending => "ComboPending".to_string(),
        ReportMatch::Late(report) => {
            checked_report(&report, id);
            "Late".to_string()
        }
        ReportMatch::Duplicate(report) => {
            checked_report(&report, id);
            "Duplicate".to_string()
        }
    }
}

fn reply_text(fills: &[Fill], unpaired: &Unpaired) -> String {
    let mut parts = Vec::new();
    if !fills.is_empty() {
        parts.push(format!("fills: {}", fills_text(fills)));
    }
    parts.extend(unpaired_parts(unpaired));
    or_nothing(&parts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum S {
    Unknown,
    ExecutionWaiting,
    ReportWaiting,
    Held,
    HeldReported,
    Unreported,
    Reported,
    SupersededNoReport,
    SupersededReported,
}

fn state_name(state: S) -> &'static str {
    match state {
        S::Unknown => "unknown",
        S::ExecutionWaiting => "execution waiting",
        S::ReportWaiting => "report waiting",
        S::Held => "held",
        S::HeldReported => "held, reported",
        S::Unreported => "handed out, no report",
        S::Reported => "handed out, reported",
        S::SupersededNoReport => "superseded, no report",
        S::SupersededReported => "superseded, reported",
    }
}

fn state_of(matcher: &FillMatcher, id: Id) -> S {
    let raw = id.raw();
    let mut at = Vec::new();
    if matcher
        .executions
        .iter()
        .any(|(execution, _)| execution.execution.execution_id == raw)
    {
        at.push(S::ExecutionWaiting);
    }

    if matcher
        .reports
        .iter()
        .any(|(report, _)| report.execution_id == raw)
    {
        at.push(S::ReportWaiting);
    }

    for parts in &matcher.combo_parts {
        for (fill, _) in parts
            .fills()
            .filter(|(fill, _)| fill.execution.execution.execution_id == raw)
        {
            at.push(if fill.commission.is_some() {
                S::HeldReported
            } else {
                S::Held
            });
        }
    }

    if let Some((_, handout)) = matcher.handouts.get(raw) {
        at.push(match handout {
            Handout::Unreported { .. } => S::Unreported,
            Handout::Reported => S::Reported,
            Handout::Superseded { reported: false } => S::SupersededNoReport,
            Handout::Superseded { reported: true } => S::SupersededReported,
        });
    }
    assert!(at.len() <= 1, "{raw} is in several places: {at:?}");
    at.pop().unwrap_or(S::Unknown)
}

#[derive(Clone, Copy, Debug)]
enum Item {
    Execution(Id),
    Report(Id),
    Pending(Id),
}

struct Scenario {
    matcher: FillMatcher,
    start: Instant,
}

impl Scenario {
    fn new(announced: bool) -> Self {
        let mut matcher = with_memory(FillMatcher::new(), MEMORY);

        if announced {
            let leg = |contract_id| ComboLeg {
                contract_id,
                ratio: 1,
                ..Default::default()
            };
            matcher.add_combo(
                PERM,
                &[leg(Id::Leg1.contract_id()), leg(Id::Leg2.contract_id())],
            );
        }
        Self {
            matcher,
            start: Instant::now(),
        }
    }

    /// The result of `call` as text, with `; spec gap` when the call logged one.
    fn recorded(&mut self, call: impl FnOnce(&mut Self) -> String) -> String {
        take_gaps();
        let result = call(self);
        let gaps = take_gaps();
        let known = "spec gap: fill matcher: state superseded, no report, event report";
        assert!(gaps.iter().all(|gap| gap == known), "unknown gaps {gaps:?}");
        if gaps.is_empty() {
            result
        } else {
            format!("{result}; spec gap")
        }
    }

    fn execution(&mut self, id: Id) -> String {
        self.recorded(|s| execution_text(s.matcher.push_execution_at(data(id, false), s.start)))
    }

    fn execution_bare(&mut self, id: Id) -> String {
        self.recorded(|s| execution_text(s.matcher.push_execution_at(data(id, true), s.start)))
    }

    fn report(&mut self, id: Id) -> String {
        self.recorded(|s| {
            let result = s.matcher.push_report_at(report(id), s.start);
            report_text(result, id)
        })
    }

    fn pending(&mut self, id: Id) -> String {
        self.recorded(|s| {
            let result = s.matcher.push_report_at(pending(id), s.start);
            report_text(result, id)
        })
    }

    fn expire(&mut self) -> String {
        self.recorded(|s| {
            let unpaired = s
                .matcher
                .take_expired_at(MAX_WAIT, s.start + MAX_WAIT + Duration::from_secs(1));
            or_nothing(&unpaired_parts(&unpaired))
        })
    }

    fn before_expiry(&mut self) -> String {
        self.recorded(|s| {
            let unpaired = s.matcher.take_expired_at(
                MAX_WAIT,
                (s.start + MAX_WAIT)
                    .checked_sub(Duration::from_millis(1))
                    .unwrap(),
            );
            or_nothing(&unpaired_parts(&unpaired))
        })
    }

    fn put_back(&mut self, id: Id) -> String {
        self.recorded(|s| match s.matcher.put_back(data(id, false)) {
            None => "taken back".to_string(),
            Some(execution) => {
                assert_eq!(
                    execution.execution.execution_id,
                    id.raw(),
                    "the execution given back"
                );
                "given back".to_string()
            }
        })
    }

    fn reply(&mut self, items: &[Item]) -> String {
        self.recorded(|s| {
            let rows = items.iter().map(|item| match *item {
                Item::Execution(id) => Executions::ExecutionData(data(id, false)),
                Item::Report(id) => Executions::CommissionAndFeesReport(report(id)),
                Item::Pending(id) => Executions::CommissionAndFeesReport(pending(id)),
            });
            let (fills, unpaired) = s.matcher.pair_executions(rows);
            reply_text(&fills, &unpaired)
        })
    }

    fn evict(&mut self) -> String {
        for index in 0..=MEMORY {
            let mut filler = data(Id::Plain, true);
            filler.execution.execution_id = format!("filler.{index}");
            filler.execution.perm_id = 0;
            let fill = self.matcher.push_execution_at(filler, self.start);
            assert!(fill.is_some(), "a filler hands itself out");
        }
        "nothing".to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Same,
    To(S),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum E {
    Execution,
    ExecutionBare,
    Report,
    Expiry,
    BeforeExpiry,
    PutBack,
    ReplyExecution,
    ReplyReport,
    ReplyBoth,
    PendingReport,
    ReplyPending,
    ReplyExecutionPending,
    Eviction,
}

const EVENTS: &[E] = &[
    E::Execution,
    E::ExecutionBare,
    E::Report,
    E::Expiry,
    E::BeforeExpiry,
    E::PutBack,
    E::ReplyExecution,
    E::ReplyReport,
    E::ReplyBoth,
    E::PendingReport,
    E::ReplyPending,
    E::ReplyExecutionPending,
    E::Eviction,
];

const STATES: &[S] = &[
    S::Unknown,
    S::ExecutionWaiting,
    S::ReportWaiting,
    S::Unreported,
    S::Reported,
];

#[derive(Clone, Copy, Debug)]
enum Step {
    Execution,
    Report,
    Expire,
}

fn build(state: S) -> Scenario {
    let mut scenario = Scenario::new(false);
    let steps: &[Step] = match state {
        S::Unknown => &[],
        S::ExecutionWaiting => &[Step::Execution],
        S::ReportWaiting => &[Step::Report],
        S::Unreported => &[Step::Execution, Step::Expire],
        S::Reported => &[Step::Execution, Step::Report],
        other => panic!("{other:?} is not a state of a single execution"),
    };
    run(&mut scenario, steps);
    scenario
}

fn run(scenario: &mut Scenario, steps: &[Step]) {
    for step in steps {
        match step {
            Step::Execution => scenario.execution(Id::Plain),
            Step::Report => scenario.report(Id::Plain),
            Step::Expire => scenario.expire(),
        };
    }
}

fn apply(scenario: &mut Scenario, on: E) -> String {
    let id = Id::Plain;
    match on {
        E::Execution => scenario.execution(id),
        E::ExecutionBare => scenario.execution_bare(id),
        E::Report => scenario.report(id),
        E::Expiry => scenario.expire(),
        E::BeforeExpiry => scenario.before_expiry(),
        E::PutBack => scenario.put_back(id),
        E::ReplyExecution => scenario.reply(&[Item::Execution(id)]),
        E::ReplyReport => scenario.reply(&[Item::Report(id)]),
        E::ReplyBoth => scenario.reply(&[Item::Execution(id), Item::Report(id)]),
        E::PendingReport => scenario.pending(id),
        E::ReplyPending => scenario.reply(&[Item::Pending(id)]),
        E::ReplyExecutionPending => scenario.reply(&[Item::Execution(id), Item::Pending(id)]),
        E::Eviction => scenario.evict(),
    }
}

/// A hand-written sequence that leaves `e1` in one of the row's states, then applies `on`.
#[derive(Clone, Copy)]
struct Example {
    steps: &'static [Step],
    on: E,
}

struct Row {
    name: &'static str,
    states: &'static [S],
    events: &'static [E],
    next: Next,
    result: &'static str,
    evidence: &'static [&'static str],
    example: Example,
}

#[allow(clippy::too_many_arguments)]
const fn row(
    name: &'static str,
    states: &'static [S],
    events: &'static [E],
    next: Next,
    result: &'static str,
    evidence: &'static [&'static str],
    example: Example,
) -> Row {
    Row {
        name,
        states,
        events,
        next,
        result,
        evidence,
        example,
    }
}

const fn ex(steps: &'static [Step], on: E) -> Example {
    Example { steps, on }
}

const TIMING: &str = "orders.md#commission-report-timing-and-values";
const REPLY: &str = "orders.md#executions-request-id-on-replies-and-live-fills";
const COMBOS_RECORDED: &str = "orders.md#combo-bag-executions-and-commissions";
const EXERCISE: &str = "orders.md#exercise_options-replies";
const OBSERVE_COMBOS: &str = "ASSUMED: observe combo fills with a raw capture for corrections, a leg before its combo-level execution, and a combo-level report";
const MEMORY_BOUND: &str = "LIBRARY: the matcher remembers a bounded number of handed-out ids";
const POLICY_DROP: &str = "LIBRARY: a repeat of a held or handed-out execution is dropped";
const POLICY_REPEAT: &str = "LIBRARY: a second report for an execution is a duplicate";
const POLICY_EITHER_ORDER: &str =
    "LIBRARY: the matcher pairs a report that arrives before its execution";
const PENDING_FEE: &str = "ASSUMED: record the commission reports of fills made during an internet outage or a degraded connection";
const POLICY_PENDING: &str = "LIBRARY: a report whose fee is exactly -1.0 is not paired; the matcher keeps nothing and the real report pairs";
const POLICY_PUT_BACK: &str =
    "LIBRARY: put_back takes back only an execution handed out without a report";
const POLICY_EXPIRY: &str = "LIBRARY: the expiry takes what has waited at least max_wait";
const POLICY_ASSEMBLY: &str =
    "LIBRARY: a combo is handed out when every leg has filled its ratio times the combo quantity";
const POLICY_ANY_ORDER: &str =
    "LIBRARY: the matcher assembles a combo whatever order its reports arrive in";
const POLICY_SEPARATE: &str =
    "LIBRARY: a combo the matcher was not told about comes as separate fills";

use Next::{Same, To};
use S::{ExecutionWaiting, ReportWaiting, Reported, Unknown, Unreported};

const ROWS: &[Row] = &[
    row(
        "execution first",
        &[Unknown],
        &[E::Execution],
        To(ExecutionWaiting),
        "nothing",
        &[TIMING],
        ex(&[], E::Execution),
    ),
    row(
        "no report expected",
        &[Unknown],
        &[E::ExecutionBare],
        To(Unreported),
        "fill e1",
        &[EXERCISE],
        ex(&[], E::ExecutionBare),
    ),
    row(
        "execution after its report",
        &[ReportWaiting],
        &[E::Execution, E::ExecutionBare],
        To(Reported),
        "fill e1 +fee",
        &[COMBOS_RECORDED, POLICY_EITHER_ORDER],
        ex(&[Step::Report], E::Execution),
    ),
    row(
        "execution repeated",
        &[ExecutionWaiting, Unreported, Reported],
        &[E::Execution, E::ExecutionBare],
        Same,
        "nothing",
        &[REPLY, POLICY_DROP, MEMORY_BOUND],
        ex(&[Step::Execution], E::Execution),
    ),
    row(
        "report first",
        &[Unknown],
        &[E::Report],
        To(ReportWaiting),
        "Waiting",
        &[COMBOS_RECORDED, POLICY_EITHER_ORDER],
        ex(&[], E::Report),
    ),
    row(
        "report pairs",
        &[ExecutionWaiting],
        &[E::Report],
        To(Reported),
        "Paired: e1 +fee",
        &[TIMING],
        ex(&[Step::Execution], E::Report),
    ),
    row(
        "report repeated while waiting",
        &[ReportWaiting],
        &[E::Report],
        Same,
        "Duplicate",
        &[POLICY_REPEAT],
        ex(&[Step::Report], E::Report),
    ),
    row(
        "report after the hand-out",
        &[Unreported],
        &[E::Report],
        To(Reported),
        "Late",
        &[REPLY],
        ex(&[Step::Execution, Step::Expire], E::Report),
    ),
    row(
        "report repeated after the hand-out",
        &[Reported],
        &[E::Report],
        Same,
        "Duplicate",
        &[REPLY, POLICY_REPEAT],
        ex(&[Step::Execution, Step::Report], E::Report),
    ),
    row(
        "before the expiry",
        &[
            Unknown,
            ExecutionWaiting,
            ReportWaiting,
            Unreported,
            Reported,
        ],
        &[E::BeforeExpiry],
        Same,
        "nothing",
        &[POLICY_EXPIRY],
        ex(&[Step::Execution], E::BeforeExpiry),
    ),
    row(
        "expiry, nothing held",
        &[Unknown, Unreported, Reported],
        &[E::Expiry],
        Same,
        "nothing",
        &[POLICY_EXPIRY],
        ex(&[], E::Expiry),
    ),
    row(
        "waiting execution expires",
        &[ExecutionWaiting],
        &[E::Expiry],
        To(Unreported),
        "unpaired executions: e1",
        &[REPLY, POLICY_EXPIRY],
        ex(&[Step::Execution], E::Expiry),
    ),
    row(
        "waiting report expires",
        &[ReportWaiting],
        &[E::Expiry],
        To(Unknown),
        "unpaired reports: e1",
        &[COMBOS_RECORDED, POLICY_EXPIRY],
        ex(&[Step::Report], E::Expiry),
    ),
    row(
        "put back",
        &[Unreported],
        &[E::PutBack],
        To(ExecutionWaiting),
        "taken back",
        &[POLICY_PUT_BACK],
        ex(&[Step::Execution, Step::Expire], E::PutBack),
    ),
    row(
        "put back refused",
        &[Unknown, ExecutionWaiting, ReportWaiting, Reported],
        &[E::PutBack],
        Same,
        "given back",
        &[POLICY_PUT_BACK],
        ex(&[Step::Execution], E::PutBack),
    ),
    row(
        "reply lists an unseen execution",
        &[Unknown],
        &[E::ReplyExecution],
        To(Unreported),
        "unpaired executions: e1",
        &[REPLY],
        ex(&[], E::ReplyExecution),
    ),
    row(
        "reply lists the execution of a waiting report",
        &[ReportWaiting],
        &[E::ReplyExecution],
        To(Reported),
        "fills: e1 +fee",
        &[REPLY, POLICY_EITHER_ORDER],
        ex(&[Step::Report], E::ReplyExecution),
    ),
    row(
        "reply repeats an execution",
        &[ExecutionWaiting, Unreported, Reported],
        &[E::ReplyExecution],
        Same,
        "nothing",
        &[REPLY, POLICY_DROP],
        ex(&[Step::Execution], E::ReplyExecution),
    ),
    row(
        "reply lists a report with no execution",
        &[Unknown],
        &[E::ReplyReport],
        Same,
        "unpaired reports: e1",
        &[REPLY],
        ex(&[], E::ReplyReport),
    ),
    row(
        "reply lists the report of a waiting execution",
        &[ExecutionWaiting],
        &[E::ReplyReport],
        To(Reported),
        "fills: e1 +fee",
        &[REPLY, TIMING],
        ex(&[Step::Execution], E::ReplyReport),
    ),
    row(
        "reply repeats a waiting report",
        &[ReportWaiting],
        &[E::ReplyReport],
        Same,
        "nothing",
        &[REPLY, POLICY_REPEAT],
        ex(&[Step::Report], E::ReplyReport),
    ),
    row(
        "reply lists the report after the hand-out",
        &[Unreported],
        &[E::ReplyReport, E::ReplyBoth],
        To(Reported),
        "unpaired reports: e1",
        &[REPLY],
        ex(&[Step::Execution, Step::Expire], E::ReplyReport),
    ),
    row(
        "reply repeats a report",
        &[Reported],
        &[E::ReplyReport, E::ReplyBoth],
        Same,
        "nothing",
        &[REPLY, POLICY_REPEAT],
        ex(&[Step::Execution, Step::Report], E::ReplyReport),
    ),
    row(
        "reply lists both",
        &[Unknown, ExecutionWaiting, ReportWaiting],
        &[E::ReplyBoth],
        To(Reported),
        "fills: e1 +fee",
        &[REPLY, TIMING],
        ex(&[], E::ReplyBoth),
    ),
    row(
        "pending report",
        &[
            Unknown,
            ExecutionWaiting,
            ReportWaiting,
            Unreported,
            Reported,
        ],
        &[E::PendingReport],
        Same,
        "Pending",
        &[PENDING_FEE, POLICY_PENDING],
        ex(&[Step::Execution], E::PendingReport),
    ),
    row(
        "reply lists a pending report",
        &[
            Unknown,
            ExecutionWaiting,
            ReportWaiting,
            Unreported,
            Reported,
        ],
        &[E::ReplyPending],
        Same,
        "pending reports: e1",
        &[PENDING_FEE, POLICY_PENDING],
        ex(&[Step::Execution], E::ReplyPending),
    ),
    row(
        "reply lists an unseen execution and a pending report",
        &[Unknown],
        &[E::ReplyExecutionPending],
        To(Unreported),
        "unpaired executions: e1; pending reports: e1",
        &[PENDING_FEE, POLICY_PENDING, REPLY],
        ex(&[], E::ReplyExecutionPending),
    ),
    row(
        "reply lists the execution of a waiting report and a pending report",
        &[ReportWaiting],
        &[E::ReplyExecutionPending],
        To(Reported),
        "fills: e1 +fee; pending reports: e1",
        &[PENDING_FEE, POLICY_PENDING, REPLY],
        ex(&[Step::Report], E::ReplyExecutionPending),
    ),
    row(
        "reply lists a held execution and a pending report",
        &[ExecutionWaiting, Unreported, Reported],
        &[E::ReplyExecutionPending],
        Same,
        "pending reports: e1",
        &[PENDING_FEE, POLICY_PENDING, REPLY],
        ex(&[Step::Execution], E::ReplyExecutionPending),
    ),
    row(
        "memory drops a handed-out id",
        &[Unreported, Reported],
        &[E::Eviction],
        To(Unknown),
        "nothing",
        &[MEMORY_BOUND],
        ex(&[Step::Execution, Step::Expire], E::Eviction),
    ),
    row(
        "memory keeps what waits",
        &[Unknown, ExecutionWaiting, ReportWaiting],
        &[E::Eviction],
        Same,
        "nothing",
        &[MEMORY_BOUND],
        ex(&[Step::Execution], E::Eviction),
    ),
];

fn matching(state: S, on: E) -> Vec<&'static Row> {
    ROWS.iter()
        .filter(|row| row.states.contains(&state) && row.events.contains(&on))
        .collect()
}

fn expected(row: &Row, state: S) -> (S, &'static str) {
    match row.next {
        Same => (state, row.result),
        To(next) => (next, row.result),
    }
}

#[rstest]
fn every_state_and_event_of_one_execution_is_one_row() {
    for &state in STATES {
        for &on in EVENTS {
            let rows = matching(state, on);
            assert_eq!(rows.len(), 1, "{state:?} {on:?}: {} rows", rows.len());
            let mut scenario = build(state);
            assert_eq!(
                state_of(&scenario.matcher, Id::Plain),
                state,
                "{state:?} is built"
            );
            let result = apply(&mut scenario, on);
            let next = state_of(&scenario.matcher, Id::Plain);
            assert_eq!(
                (next, result.as_str()),
                expected(rows[0], state),
                "{state:?} {on:?}: row {:?}",
                rows[0].name
            );
        }
    }
}

/// A rule that expects no report hands the execution out as the expiry does.
#[rstest]
fn an_execution_handed_out_by_the_rule_behaves_as_one_handed_out_by_the_expiry() {
    for &on in EVENTS {
        let mut by_expiry = build(Unreported);
        let mut by_rule = Scenario::new(false);
        assert_eq!(by_rule.execution_bare(Id::Plain), "fill e1");
        assert_eq!(state_of(&by_rule.matcher, Id::Plain), Unreported);
        let by_expiry_result = apply(&mut by_expiry, on);
        let by_rule_result = apply(&mut by_rule, on);
        assert_eq!(by_rule_result, by_expiry_result, "{on:?}");
        assert_eq!(
            state_of(&by_rule.matcher, Id::Plain),
            state_of(&by_expiry.matcher, Id::Plain),
            "{on:?}"
        );
    }
}

#[rstest]
fn each_row_has_an_example_that_holds() {
    for row in ROWS {
        let mut scenario = Scenario::new(false);
        run(&mut scenario, row.example.steps);
        let before = state_of(&scenario.matcher, Id::Plain);
        let result = apply(&mut scenario, row.example.on);
        let next = state_of(&scenario.matcher, Id::Plain);
        assert!(
            row.states.contains(&before),
            "{}: the example starts in {before:?}",
            row.name
        );
        assert!(
            row.events.contains(&row.example.on),
            "{}: the example's event",
            row.name
        );
        assert_eq!(
            (next, result.as_str()),
            expected(row, before),
            "{}",
            row.name
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Arrival {
    Execution(Id),
    ExecutionBare(Id),
    Report(Id),
    Pending(Id),
    Expire,
    PutBack(Id),
    Reply(&'static [Item]),
}

struct Sequence {
    name: &'static str,
    announced: bool,
    arrivals: &'static [Arrival],
    results: &'static [&'static str],
    after: &'static str,
    evidence: &'static [&'static str],
}

fn arrive(scenario: &mut Scenario, arrival: Arrival) -> String {
    match arrival {
        Arrival::Execution(id) => scenario.execution(id),
        Arrival::ExecutionBare(id) => scenario.execution_bare(id),
        Arrival::Report(id) => scenario.report(id),
        Arrival::Pending(id) => scenario.pending(id),
        Arrival::Expire => scenario.expire(),
        Arrival::PutBack(id) => scenario.put_back(id),
        Arrival::Reply(items) => scenario.reply(items),
    }
}

fn mentioned(arrivals: &[Arrival]) -> Vec<Id> {
    let mut ids = Vec::new();
    let mut add = |id: Id| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };

    for arrival in arrivals {
        match *arrival {
            Arrival::Execution(id)
            | Arrival::ExecutionBare(id)
            | Arrival::Report(id)
            | Arrival::Pending(id)
            | Arrival::PutBack(id) => add(id),
            Arrival::Reply(items) => {
                for item in items {
                    match *item {
                        Item::Execution(id) | Item::Report(id) | Item::Pending(id) => add(id),
                    }
                }
            }
            Arrival::Expire => {}
        }
    }
    IDS.into_iter().filter(|id| ids.contains(id)).collect()
}

fn after_text(scenario: &Scenario, ids: &[Id]) -> String {
    ids.iter()
        .map(|&id| {
            format!(
                "{}: {}",
                id.name(),
                state_name(state_of(&scenario.matcher, id))
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn play(sequence: &Sequence) -> (Vec<String>, String) {
    let mut scenario = Scenario::new(sequence.announced);
    let results = sequence
        .arrivals
        .iter()
        .map(|&arrival| arrive(&mut scenario, arrival))
        .collect();
    (
        results,
        after_text(&scenario, &mentioned(sequence.arrivals)),
    )
}

use Arrival::{
    Execution as Exec, ExecutionBare as ExecBare, Expire, Pending as Pend, PutBack, Reply,
    Report as Rep,
};
use Id::{Combo, Leg1, Leg2, Revision};
use Item::{Execution as ReplyExec, Pending as ReplyPend, Report as ReplyRep};

const REPLAY: &[Item] = &[
    ReplyExec(Combo),
    ReplyExec(Leg1),
    ReplyExec(Leg2),
    ReplyRep(Leg1),
    ReplyRep(Leg2),
];
const REPLAY_WITHOUT_LAST_REPORT: &[Item] = &[
    ReplyExec(Combo),
    ReplyExec(Leg1),
    ReplyExec(Leg2),
    ReplyRep(Leg1),
];
const REPLAY_WITH_REVISION: &[Item] = &[
    ReplyExec(Combo),
    ReplyExec(Leg1),
    ReplyRep(Leg1),
    ReplyExec(Revision),
    ReplyRep(Revision),
    ReplyExec(Leg2),
    ReplyRep(Leg2),
];
const REPLAY_WITH_REVISION_NO_FIRST_REPORT: &[Item] = &[
    ReplyExec(Combo),
    ReplyExec(Leg1),
    ReplyExec(Revision),
    ReplyRep(Revision),
    ReplyExec(Leg2),
    ReplyRep(Leg2),
];
const REPLAY_LEG_1_REPORT: &[Item] = &[ReplyRep(Leg1)];
const REPLAY_PENDING: &[Item] = &[
    ReplyExec(Combo),
    ReplyExec(Leg1),
    ReplyExec(Leg2),
    ReplyPend(Leg1),
    ReplyRep(Leg2),
];
const REPLAY_PENDING_THEN_REAL: &[Item] = &[
    ReplyExec(Combo),
    ReplyExec(Leg1),
    ReplyExec(Leg2),
    ReplyPend(Leg1),
    ReplyRep(Leg1),
    ReplyRep(Leg2),
];

const SEQUENCES: &[Sequence] = &[
    Sequence {
        name: "recorded order",
        announced: true,
        arrivals: &[Exec(Combo), Exec(Leg1), Exec(Leg2), Rep(Leg1), Rep(Leg2)],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "Paired: combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[COMBOS_RECORDED, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "reports in the other order",
        announced: true,
        arrivals: &[Exec(Combo), Exec(Leg1), Exec(Leg2), Rep(Leg2), Rep(Leg1)],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "Paired: combo [leg 2 +fee, leg 1 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[POLICY_ANY_ORDER, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "first report before the second leg's execution",
        announced: true,
        arrivals: &[Exec(Combo), Exec(Leg1), Rep(Leg1), Exec(Leg2), Rep(Leg2)],
        results: &[
            "nothing",
            "nothing",
            "ComboPending",
            "nothing",
            "Paired: combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[POLICY_ANY_ORDER, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "reports before the legs",
        announced: true,
        arrivals: &[Exec(Combo), Rep(Leg1), Rep(Leg2), Exec(Leg1), Exec(Leg2)],
        results: &[
            "nothing",
            "Waiting",
            "Waiting",
            "nothing",
            "fill combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[COMBOS_RECORDED, POLICY_ANY_ORDER, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "reports before all executions",
        announced: true,
        arrivals: &[Rep(Leg1), Rep(Leg2), Exec(Combo), Exec(Leg1), Exec(Leg2)],
        results: &[
            "Waiting",
            "Waiting",
            "nothing",
            "nothing",
            "fill combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[COMBOS_RECORDED, POLICY_ANY_ORDER, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "legs before the combo-level execution",
        announced: true,
        arrivals: &[Exec(Leg1), Exec(Leg2), Rep(Leg1), Rep(Leg2), Exec(Combo)],
        results: &[
            "nothing",
            "nothing",
            "ComboPending",
            "ComboPending",
            "fill combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a leg that expects no report",
        announced: true,
        arrivals: &[Exec(Combo), ExecBare(Leg1), Exec(Leg2), Rep(Leg2)],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "Paired: combo [leg 1, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, no report; leg 2: handed out, reported",
        evidence: &[EXERCISE, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a report for the combo-level execution",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Rep(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Rep(Leg1),
            Rep(Leg2),
        ],
        results: &[
            "nothing",
            "ComboPending",
            "nothing",
            "nothing",
            "ComboPending",
            "Paired: combo +fee [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, reported; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "not announced",
        announced: false,
        arrivals: &[Exec(Combo), Exec(Leg1), Exec(Leg2), Rep(Leg1), Rep(Leg2)],
        results: &[
            "fill combo",
            "nothing",
            "nothing",
            "Paired: leg 1 +fee",
            "Paired: leg 2 +fee",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[COMBOS_RECORDED, POLICY_SEPARATE],
    },
    Sequence {
        name: "expiry after the combo-level execution",
        announced: true,
        arrivals: &[Exec(Combo), Expire],
        results: &["nothing", "unpaired fills: combo"],
        after: "combo: handed out, no report",
        evidence: &[COMBOS_RECORDED, POLICY_EXPIRY],
    },
    Sequence {
        name: "expiry after the first leg",
        announced: true,
        arrivals: &[Exec(Combo), Exec(Leg1), Expire],
        results: &["nothing", "nothing", "unpaired fills: combo [leg 1]"],
        after: "combo: handed out, no report; leg 1: handed out, no report",
        evidence: &[COMBOS_RECORDED, POLICY_EXPIRY],
    },
    Sequence {
        name: "expiry after both legs",
        announced: true,
        arrivals: &[Exec(Combo), Exec(Leg1), Exec(Leg2), Expire],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "unpaired fills: combo [leg 1, leg 2]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, no report; leg 2: handed out, no report",
        evidence: &[COMBOS_RECORDED, POLICY_EXPIRY],
    },
    Sequence {
        name: "expiry after the first report, then the second report",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Rep(Leg1),
            Expire,
            Rep(Leg2),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "unpaired fills: combo [leg 1 +fee, leg 2]",
            "Late",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[COMBOS_RECORDED, POLICY_EXPIRY],
    },
    Sequence {
        name: "expiry after the combo is complete",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Rep(Leg1),
            Rep(Leg2),
            Expire,
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "Paired: combo [leg 1 +fee, leg 2 +fee]",
            "nothing",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[COMBOS_RECORDED, POLICY_EXPIRY],
    },
    Sequence {
        name: "reports only",
        announced: true,
        arrivals: &[Rep(Leg1), Rep(Leg2), Expire],
        results: &["Waiting", "Waiting", "unpaired reports: leg 1, leg 2"],
        after: "leg 1: unknown; leg 2: unknown",
        evidence: &[COMBOS_RECORDED, POLICY_EXPIRY],
    },
    Sequence {
        name: "a leg expires before the combo-level execution",
        announced: true,
        arrivals: &[Exec(Leg1), Expire, Exec(Combo), Expire],
        results: &[
            "nothing",
            "unpaired fills: leg 1",
            "nothing",
            "unpaired fills: combo",
        ],
        after: "combo: handed out, no report; leg 1: handed out, no report",
        evidence: &[OBSERVE_COMBOS, POLICY_EXPIRY],
    },
    Sequence {
        name: "put back a leg handed out with its combo",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Expire,
            PutBack(Leg1),
            Rep(Leg1),
            Expire,
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "unpaired fills: combo [leg 1, leg 2]",
            "taken back",
            "ComboPending",
            "unpaired fills: leg 1 +fee",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, no report",
        evidence: &[POLICY_PUT_BACK],
    },
    Sequence {
        name: "reply, not announced",
        announced: false,
        arrivals: &[Reply(REPLAY)],
        results: &["fills: combo [leg 1 +fee, leg 2 +fee]"],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[REPLY, COMBOS_RECORDED],
    },
    Sequence {
        name: "reply, announced",
        announced: true,
        arrivals: &[Reply(REPLAY)],
        results: &["fills: combo [leg 1 +fee, leg 2 +fee]"],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[REPLY, COMBOS_RECORDED],
    },
    Sequence {
        name: "reply without the last report, then the report",
        announced: false,
        arrivals: &[Reply(REPLAY_WITHOUT_LAST_REPORT), Rep(Leg2)],
        results: &["unpaired fills: combo [leg 1 +fee, leg 2]", "Late"],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[REPLY, COMBOS_RECORDED],
    },
    Sequence {
        name: "reply after live parts",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Rep(Leg1),
            Reply(REPLAY),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "fills: combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[REPLY, COMBOS_RECORDED],
    },
    Sequence {
        name: "a revision replaces a reported leg",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Rep(Leg1),
            Exec(Revision),
            Rep(Revision),
            Exec(Leg2),
            Rep(Leg2),
            Rep(Leg1),
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "ComboPending",
            "nothing",
            "ComboPending",
            "nothing",
            "Paired: combo [leg 1 revision +fee, leg 2 +fee]",
            "Duplicate",
            "Duplicate",
        ],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 2: handed out, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a revision replaces a leg with no report",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Revision),
            Rep(Revision),
            Exec(Leg2),
            Rep(Leg2),
            Rep(Leg1),
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "nothing",
            "Paired: combo [leg 1 revision +fee, leg 2 +fee]",
            "Duplicate; spec gap",
            "Duplicate",
        ],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 2: handed out, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a revision replaces a leg while the other leg is reported",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg2),
            Rep(Leg2),
            Exec(Leg1),
            Exec(Revision),
            Rep(Revision),
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "ComboPending",
            "nothing",
            "nothing",
            "Paired: combo [leg 2 +fee, leg 1 revision +fee]",
            "Duplicate; spec gap",
        ],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 2: handed out, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a revision replaces a reported leg at the expiry",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Rep(Leg1),
            Exec(Revision),
            Rep(Revision),
            Expire,
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "ComboPending",
            "nothing",
            "ComboPending",
            "unpaired fills: combo [leg 1 revision +fee]",
            "Duplicate",
        ],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_EXPIRY],
    },
    Sequence {
        name: "a revision replaces a leg with no report at the expiry",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Revision),
            Rep(Revision),
            Expire,
            Rep(Leg1),
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "ComboPending",
            "unpaired fills: combo [leg 1 revision +fee]",
            "Duplicate; spec gap",
            "Duplicate",
        ],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, POLICY_EXPIRY],
    },
    Sequence {
        name: "reply with a revision, twice",
        announced: false,
        arrivals: &[Reply(REPLAY_WITH_REVISION), Reply(REPLAY_WITH_REVISION)],
        results: &["fills: combo [leg 1 revision +fee, leg 2 +fee]", "nothing"],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 2: handed out, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, REPLY],
    },
    Sequence {
        name: "reply with a revision and no report for the replaced leg",
        announced: false,
        arrivals: &[
            Reply(REPLAY_WITH_REVISION_NO_FIRST_REPORT),
            Reply(REPLAY_LEG_1_REPORT),
            Reply(REPLAY_LEG_1_REPORT),
        ],
        results: &[
            "fills: combo [leg 1 revision +fee, leg 2 +fee]",
            "nothing; spec gap",
            "nothing",
        ],
        after: "combo: handed out, no report; leg 1: superseded, reported; leg 2: handed out, reported; leg 1 revision: handed out, reported",
        evidence: &[OBSERVE_COMBOS, REPLY],
    },
    Sequence {
        name: "a pending report, then the real one",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Pend(Leg1),
            Rep(Leg1),
            Rep(Leg2),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "Pending",
            "ComboPending",
            "Paired: combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[PENDING_FEE, POLICY_PENDING, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a pending report before the leg",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Pend(Leg1),
            Exec(Leg1),
            Rep(Leg1),
            Exec(Leg2),
            Rep(Leg2),
        ],
        results: &[
            "nothing",
            "Pending",
            "nothing",
            "ComboPending",
            "nothing",
            "Paired: combo [leg 1 +fee, leg 2 +fee]",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[PENDING_FEE, POLICY_PENDING, POLICY_ASSEMBLY],
    },
    Sequence {
        name: "a pending report and no real one",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Pend(Leg1),
            Rep(Leg2),
            Expire,
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "Pending",
            "ComboPending",
            "unpaired fills: combo [leg 2 +fee, leg 1]",
            "Late",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[PENDING_FEE, POLICY_PENDING, POLICY_EXPIRY],
    },
    Sequence {
        name: "a pending report for a leg handed out with its combo",
        announced: true,
        arrivals: &[
            Exec(Combo),
            Exec(Leg1),
            Exec(Leg2),
            Expire,
            Pend(Leg1),
            Rep(Leg1),
        ],
        results: &[
            "nothing",
            "nothing",
            "nothing",
            "unpaired fills: combo [leg 1, leg 2]",
            "Pending",
            "Late",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, no report",
        evidence: &[PENDING_FEE, POLICY_PENDING],
    },
    Sequence {
        name: "reply with a pending report and no real one, then the real one",
        announced: false,
        arrivals: &[Reply(REPLAY_PENDING), Rep(Leg1)],
        results: &[
            "unpaired fills: combo [leg 1, leg 2 +fee]; pending reports: leg 1",
            "Late",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[PENDING_FEE, POLICY_PENDING, REPLY],
    },
    Sequence {
        name: "reply with a pending report, then the real one",
        announced: false,
        arrivals: &[Reply(REPLAY_PENDING_THEN_REAL)],
        results: &["fills: combo [leg 1 +fee, leg 2 +fee]; pending reports: leg 1"],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[PENDING_FEE, POLICY_PENDING, REPLY],
    },
    Sequence {
        name: "put back a leg of a combo assembled from a reply",
        announced: false,
        arrivals: &[Reply(REPLAY_WITHOUT_LAST_REPORT), PutBack(Leg2), Rep(Leg2)],
        results: &[
            "unpaired fills: combo [leg 1 +fee, leg 2]",
            "taken back",
            "Paired: leg 2 +fee",
        ],
        after: "combo: handed out, no report; leg 1: handed out, reported; leg 2: handed out, reported",
        evidence: &[POLICY_PUT_BACK, REPLY],
    },
];

#[rstest]
fn every_sequence_returns_and_ends_as_its_row_says() {
    for sequence in SEQUENCES {
        assert_eq!(
            sequence.results.len(),
            sequence.arrivals.len(),
            "{}: one result per arrival",
            sequence.name
        );
        let (results, after) = play(sequence);
        assert_eq!(results, sequence.results, "{}", sequence.name);
        assert_eq!(after, sequence.after, "{}", sequence.name);
    }
}

/// A call before the expiry changes nothing, after every arrival of every sequence.
#[rstest]
fn a_call_before_the_expiry_changes_nothing_in_any_sequence() {
    for sequence in SEQUENCES {
        let ids = mentioned(sequence.arrivals);
        for prefix in 0..=sequence.arrivals.len() {
            let mut scenario = Scenario::new(sequence.announced);
            for &arrival in &sequence.arrivals[..prefix] {
                arrive(&mut scenario, arrival);
            }
            let held = after_text(&scenario, &ids);
            assert_eq!(
                scenario.before_expiry(),
                "nothing",
                "{} after {prefix} arrivals",
                sequence.name
            );
            assert_eq!(
                after_text(&scenario, &ids),
                held,
                "{} after {prefix} arrivals",
                sequence.name
            );
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Arrives {
    Execution,
    Pending,
    Real,
}

/// A pending report never pairs: the real report does, once, with the real fee, whichever of the
/// execution, the pending report and the real report comes first.
#[rstest]
fn a_pending_report_then_the_real_one_pairs_once_with_the_real_fee() {
    use Arrives::{Execution, Pending, Real};

    let orders: [([Arrives; 3], [&str; 3]); 4] = [
        (
            [Execution, Pending, Real],
            ["nothing", "Pending", "Paired: e1 +fee"],
        ),
        (
            [Pending, Execution, Real],
            ["Pending", "nothing", "Paired: e1 +fee"],
        ),
        (
            [Pending, Real, Execution],
            ["Pending", "Waiting", "fill e1 +fee"],
        ),
        (
            [Real, Pending, Execution],
            ["Waiting", "Pending", "fill e1 +fee"],
        ),
    ];

    for (arrivals, expected) in orders {
        let mut scenario = Scenario::new(false);
        let results: Vec<String> = arrivals
            .iter()
            .map(|arrival| match arrival {
                Execution => scenario.execution(Id::Plain),
                Pending => scenario.pending(Id::Plain),
                Real => scenario.report(Id::Plain),
            })
            .collect();
        assert_eq!(results, expected, "{arrivals:?}");
        assert_eq!(
            state_of(&scenario.matcher, Id::Plain),
            S::Reported,
            "{arrivals:?}"
        );
    }
}

/// A pending report alone changes nothing: the expiry hands the execution out without a fee, and
/// the real report is then late.
#[rstest]
fn a_pending_report_alone_leaves_the_execution_to_the_expiry() {
    let mut scenario = Scenario::new(false);
    let results = [
        scenario.execution(Id::Plain),
        scenario.pending(Id::Plain),
        scenario.expire(),
        scenario.report(Id::Plain),
    ];
    assert_eq!(
        results,
        ["nothing", "Pending", "unpaired executions: e1", "Late"]
    );
}

/// A reply that lists an execution with only a pending report returns both: the execution as
/// unpaired, and the report, the only copy, in `Unpaired::pending`.
#[rstest]
fn a_reply_returns_a_pending_report_beside_its_unpaired_execution() {
    let mut matcher = FillMatcher::new();
    let rows = [
        Executions::ExecutionData(data(Id::Plain, false)),
        Executions::CommissionAndFeesReport(pending(Id::Plain)),
    ];
    let (fills, unpaired) = matcher.pair_executions(rows);
    let executions: Vec<&str> = unpaired
        .executions
        .iter()
        .map(|data| data.execution.execution_id.as_str())
        .collect();
    let pending: Vec<(&str, f64)> = unpaired
        .pending
        .iter()
        .map(|report| (report.execution_id.as_str(), report.commission_and_fees))
        .collect();
    assert_eq!(executions, [Id::Plain.raw()]);
    assert_eq!(pending, [(Id::Plain.raw(), -1.0)]);
    assert!(fills.is_empty() && unpaired.reports.is_empty() && unpaired.fills.is_empty());
}

#[rstest]
fn rows_cite_evidence() {
    for row in ROWS {
        spec_evidence::check(TRANSITIONS, row.name, row.evidence);
    }

    for sequence in SEQUENCES {
        spec_evidence::check(TRANSITIONS, sequence.name, sequence.evidence);
    }
}

fn event_name(on: E) -> &'static str {
    match on {
        E::Execution => "execution",
        E::ExecutionBare => "execution, no report expected",
        E::Report => "report",
        E::Expiry => "expiry",
        E::BeforeExpiry => "before expiry",
        E::PutBack => "put back",
        E::ReplyExecution => "reply lists the execution",
        E::ReplyReport => "reply lists the report",
        E::ReplyBoth => "reply lists both",
        E::PendingReport => "pending report",
        E::ReplyPending => "reply lists a pending report",
        E::ReplyExecutionPending => "reply lists the execution and a pending report",
        E::Eviction => "eviction",
    }
}

fn step_name(step: Step) -> &'static str {
    match step {
        Step::Execution => "execution of `e1`",
        Step::Report => "report of `e1`",
        Step::Expire => "expiry",
    }
}

fn example_name(example: Example) -> String {
    let mut parts: Vec<String> = example
        .steps
        .iter()
        .map(|&step| step_name(step).to_string())
        .collect();
    parts.push(format!("then {} of `e1`", event_name(example.on)));
    parts.join("; ")
}

fn joined<T: Copy>(items: &[T], name: impl Fn(T) -> &'static str) -> String {
    items
        .iter()
        .map(|&item| name(item))
        .collect::<Vec<_>>()
        .join("<br>")
}

fn render_rows() -> String {
    let mut table = String::from(
        "| Rule | State | Event | Next state | Result | Example | Evidence |\n| --- | --- | --- | --- | --- | --- | --- |\n",
    );

    for row in ROWS {
        let next = match row.next {
            Same => "same",
            To(next) => state_name(next),
        };
        table += &format!(
            "| {} | {} | {} | {next} | {} | {} | {} |\n",
            row.name,
            joined(row.states, state_name),
            joined(row.events, event_name),
            row.result,
            example_name(row.example),
            spec_evidence::cell(row.evidence)
        );
    }
    table
}

fn arrival_name(arrival: Arrival) -> String {
    match arrival {
        Arrival::Execution(id) => format!("{} execution", id.name()),
        Arrival::ExecutionBare(id) => format!("{} execution, no report expected", id.name()),
        Arrival::Report(id) => format!("{} report", id.name()),
        Arrival::Pending(id) => format!("{} pending report", id.name()),
        Arrival::Expire => "expiry".to_string(),
        Arrival::PutBack(id) => format!("put back {}", id.name()),
        Arrival::Reply(items) => {
            let items: Vec<String> = items
                .iter()
                .map(|item| match *item {
                    Item::Execution(id) => format!("{} execution", id.name()),
                    Item::Report(id) => format!("{} report", id.name()),
                    Item::Pending(id) => format!("{} pending report", id.name()),
                })
                .collect();
            format!("reply with {}", items.join(", "))
        }
    }
}

fn numbered(items: impl Iterator<Item = String>) -> String {
    items
        .enumerate()
        .map(|(index, item)| format!("{}. {item}", index + 1))
        .collect::<Vec<_>>()
        .join("<br>")
}

fn render_sequences() -> String {
    let mut table = String::from(
        "| Rule | Combo | Arrivals | Each arrival returns | Afterwards | Evidence |\n| --- | --- | --- | --- | --- | --- |\n",
    );

    for sequence in SEQUENCES {
        table += &format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            sequence.name,
            if sequence.announced {
                "announced"
            } else {
                "not announced"
            },
            numbered(
                sequence
                    .arrivals
                    .iter()
                    .map(|&arrival| arrival_name(arrival))
            ),
            numbered(sequence.results.iter().map(|result| result.to_string())),
            sequence.after.replace("; ", "<br>"),
            spec_evidence::cell(sequence.evidence)
        );
    }
    table
}

#[rstest]
fn transitions_file_mirrors_the_tables() {
    spec_evidence::assert_mirrored(TRANSITIONS, "fill matcher, one execution", &render_rows());
    spec_evidence::assert_mirrored(TRANSITIONS, "fill matcher, combo", &render_sequences());
}
