use std::collections::BTreeSet;
use std::sync::Arc;

use evolve_knowdit_project::{CodeIndex, ExtentFunction};
use evolve_knowdit_types::{
    CellRef, Dimension, MatrixDraft, Property, ScenarioRound, ScenarioSet, Subject, SubjectRow,
    VerificationTask,
};

/// What a validator found in one submission. `errors` must be fixed before the submission is
/// accepted. `doubts` question a choice the agent may hold to (a function outside the listing
/// it was given, a grouping the level definition discourages): each is answered once, and a
/// later submission that keeps the questioned choice is accepted on that point.
#[derive(Debug, Clone, Default)]
pub struct Problems {
    pub errors: Vec<String>,
    pub doubts: Vec<String>,
}

/// Checks a submitted level draft against the structure rules and the code index.
#[derive(Debug, Clone)]
pub struct DraftValidator {
    pub index: Arc<CodeIndex>,
    pub dimension: Dimension,
    pub max_properties: usize,
}

impl DraftValidator {
    pub fn validate(&self, draft: &MatrixDraft) -> Problems {
        let mut problems = Problems::default();
        let errors = &mut problems.errors;
        if draft.dimension != self.dimension {
            errors.push(format!(
                "dimension must be `{}`, found `{}`",
                self.dimension, draft.dimension
            ));
        }
        errors.extend(draft.structural_errors(self.max_properties));
        for subject in &draft.subjects {
            let mut anchored = true;
            for anchor in &subject.anchors {
                if let Some(err) = self.index.anchor_error(anchor, true) {
                    errors.push(format!("subject {}: {err}", subject.id));
                    anchored = false;
                }
            }
            if !anchored {
                continue;
            }
            if self.index.extent_functions(&subject.anchors).is_empty() {
                problems.doubts.push(format!(
                    "subject {}: no project function belongs to it through its anchors (none declares, inherits, writes or reads what they name), so its row could anchor no obligation in its own code. Anchor the functions that create, move or settle it, or keep the subject as it is if it truly has none",
                    subject.id
                ));
            }
            if self.dimension == Dimension::OperationFlow {
                let groups = self.index.settlement_groups(&subject.anchors);
                if groups.len() > 1 {
                    problems.doubts.push(format!(
                        "subject {} groups entry points with different settlement paths ({}): an operation subject is one entry point with its overloads and the thin wrappers that call it. Make each group its own subject, or keep the grouping if these entry points do share one settlement path",
                        subject.id,
                        groups.iter().map(|g| g.join(", ")).collect::<Vec<_>>().join(" | ")
                    ));
                }
            }
        }
        for exclusion in &draft.subject_exclusions {
            if let Some(err) = self.index.anchor_error(&exclusion.anchor, false) {
                errors.push(format!("subject exclusion: {err}"));
            }
        }
        let gaps = self.index.completeness_gaps(
            self.dimension,
            &draft.subjects,
            &draft.subject_exclusions,
        );
        if !gaps.is_empty() {
            let shown: Vec<String> = gaps.iter().take(40).map(|g| g.to_string()).collect();
            errors.push(format!(
                "{} inventory entries are neither anchored by a subject nor listed under subject_exclusions with a reason: {}{}",
                gaps.len(),
                shown.join("; "),
                if gaps.len() > shown.len() { "; ..." } else { "" }
            ));
        }
        problems
    }
}

/// Checks a submitted subject row: the structure rules plus the anchors of every obligation,
/// which must name code the index resolves, at least one function each. An anchor outside the
/// subject's listed functions is kept only with the obligation's `reach`, the agent's argument
/// for how it reaches the subject.
#[derive(Debug, Clone)]
pub struct RowValidator {
    pub index: Arc<CodeIndex>,
    pub subject: Subject,
    pub properties: Vec<Property>,
}

impl RowValidator {
    pub fn validate(&self, row: &SubjectRow) -> Problems {
        let mut errors = row.structural_errors(&self.subject.id, &self.properties);
        let subject_functions: BTreeSet<(String, String)> = self
            .index
            .extent_functions(&self.subject.anchors)
            .into_iter()
            .map(|f| (f.contract, f.function))
            .collect();
        for o in &row.obligations {
            if o.anchors.is_empty() {
                errors.push(format!(
                    "obligation {}: list its `anchors`: the functions of this subject through which an unprivileged sequence could reach the violation post-state (file, contract, function) and the state it reads",
                    o.property_id
                ));
                continue;
            }
            let mut named_functions = 0;
            let mut outside = Vec::new();
            for anchor in &o.anchors {
                if let Some(err) = self.index.anchor_error(anchor, false) {
                    errors.push(format!("obligation {} anchor: {err}", o.property_id));
                    continue;
                }
                if anchor.function.is_some() {
                    named_functions += 1;
                }
                let bound = self.index.anchored_functions(std::slice::from_ref(anchor));
                if anchor.function.is_some() && bound.is_empty() {
                    errors.push(format!(
                        "obligation {} anchor {anchor}: that contract neither declares nor inherits the function",
                        o.property_id
                    ));
                    continue;
                }
                if !bound
                    .iter()
                    .any(|f| subject_functions.contains(&(f.contract.clone(), f.function.clone())))
                {
                    outside.push(anchor.to_string());
                }
            }
            if !outside.is_empty() && o.reach.trim().is_empty() {
                errors.push(format!(
                    "obligation {}: {} {} not among this subject's listed functions. If the violation is reached through {}, keep {} and state in `reach` the call path from each into this subject's code or state; otherwise anchor listed functions",
                    o.property_id,
                    outside.join(", "),
                    if outside.len() == 1 { "is" } else { "are" },
                    if outside.len() == 1 { "it" } else { "them" },
                    if outside.len() == 1 { "it" } else { "them" },
                ));
            }
            if named_functions == 0 {
                errors.push(format!(
                    "obligation {}: at least one anchor must name a function (the entry point or writer through which the violation post-state is reached)",
                    o.property_id
                ));
            }
        }
        Problems {
            errors,
            doubts: Vec::new(),
        }
    }
}

/// Checks the task one obligation cell's agent submits: its witness, its function (a project
/// function; one outside the listing handed to the agent is questioned once), and its ledger
/// (every consumed entry with kind and decider; every bind an entry of `consumes` with the
/// check and what it fixes).
#[derive(Debug, Clone)]
pub struct TaskValidator {
    pub cell: CellRef,
    /// The functions listed to the agent: those the subject's and the obligation's anchors
    /// reach ([`CodeIndex::extent_functions`]).
    pub functions: Vec<ExtentFunction>,
    /// Every `(contract, function)` the project exposes, declared or inherited.
    pub exposed: BTreeSet<(String, String)>,
}

impl TaskValidator {
    /// Whether the listing handed to the agent has this function.
    pub fn lists(&self, contract: &str, function: &str) -> bool {
        self.functions
            .iter()
            .any(|f| f.contract == contract && f.function == function)
    }

    pub fn validate(&self, task: &VerificationTask) -> Problems {
        let mut errors = Vec::new();
        let mut doubts = Vec::new();
        match task.cells.as_slice() {
            [only] if only.cell == self.cell => {
                if only.violation.trim().is_empty() {
                    errors.push("`violation` is empty: the post-state, over project state, that shows this obligation failing".to_string());
                }
            }
            _ => errors.push(format!("the task discharges exactly cell {}", self.cell)),
        }
        for (name, value) in [("claim", &task.claim), ("title", &task.title)] {
            if value.trim().is_empty() {
                errors.push(format!("`{name}` is empty"));
            }
        }
        let Some(function) = &task.function else {
            errors.push("no `function`: the task is the ledger of the function through which the cell's violation is reached (copy `contract` and `function` from the listing)".to_string());
            return Problems { errors, doubts };
        };
        if !self.lists(&function.contract, &function.function) {
            if !self
                .exposed
                .contains(&(function.contract.clone(), function.function.clone()))
            {
                errors.push(format!(
                    "function {function} is not a function of the project: `{}` neither declares nor inherits `{}`; copy `contract` and `function` from the listing or the code",
                    function.contract, function.function
                ));
                return Problems { errors, doubts };
            }
            doubts.push(format!(
                "function {function} is not among the functions listed for this cell. If the violation goes through it, keep it and say in `claim` how it reaches the obligation; otherwise name a listed function"
            ));
        }
        if task.consumes.iter().all(|c| c.input.trim().is_empty()) {
            errors.push(format!(
                "`consumes` is empty: list every value, identity, record and moment {function} reads to decide its effect, one entry each with its kind and who decides it"
            ));
        }
        let mut consumes: BTreeSet<&str> = BTreeSet::new();
        for c in &task.consumes {
            if c.input.trim().is_empty() {
                errors.push("a `consumes` entry has no `input`".to_string());
                continue;
            }
            if c.decided_by.trim().len() < 3 {
                errors.push(format!(
                    "`consumes` entry `{}` has no `decided_by`: who decides its value as the function runs (the caller, the signer, the owner, the callee <contract>, storage written by <entry point>, the block, a constant)",
                    c.input
                ));
            }
            if !consumes.insert(c.input.trim()) {
                errors.push(format!("`consumes` lists `{}` twice; keep one entry", c.input));
            }
        }
        for b in &task.binds {
            if !consumes.contains(b.input.trim()) {
                errors.push(format!(
                    "`binds` entry `{}` is not an entry of `consumes`; every bound input is one consumed entry, copied exactly",
                    b.input
                ));
                continue;
            }
            if b.check.trim().is_empty() || b.fixes.trim().is_empty() {
                errors.push(format!(
                    "`binds` entry `{}` needs `check` (what it requires and where: Contract.function, file:line) and `fixes` (what the value is fixed to)",
                    b.input
                ));
            }
        }
        Problems { errors, doubts }
    }
}

/// Checks one round of scenarios a task's unit agent submits. Each scenario names the open
/// inputs it drives (at most `max_drivers`, each among its moves) and moves only what its
/// route sets (at most `max_moves_percent` of the open inputs, never fewer than
/// `min_moves_cap`); no two scenarios of the task drive the same inputs; every move, driver
/// and dismissal is an open input copied exactly; every call is a project function (one
/// outside the listing is questioned once). The round that ends the search (`done`, the last
/// round, or the one that fills `max_total`) leaves every open input driven or dismissed.
#[derive(Debug, Clone)]
pub struct UnitsValidator {
    pub task: VerificationTask,
    /// The functions listed to the agent: the task agent's listing plus the task's function.
    pub functions: Vec<ExtentFunction>,
    /// Every `(contract, function)` the project exposes, declared or inherited.
    pub exposed: BTreeSet<(String, String)>,
    /// What the earlier rounds accepted.
    pub prior: ScenarioSet,
    /// Most scenarios in one round, and in all rounds together.
    pub max_scenarios: usize,
    pub max_total: usize,
    pub max_drivers: usize,
    pub max_moves_percent: usize,
    pub min_moves_cap: usize,
    /// Rounds that run before `done` may end the search.
    pub min_rounds: usize,
    /// Most open inputs dismissed over all rounds, as a percentage of the open inputs.
    pub max_dismissed_percent: usize,
    /// Rounds the agent still gets, this one included.
    pub rounds_left: usize,
}

impl UnitsValidator {
    /// Most moves one scenario may list.
    pub fn moves_cap(&self) -> usize {
        let open = self.task.open_inputs().len();
        (open * self.max_moves_percent / 100)
            .max(self.min_moves_cap)
            .max(self.drivers_cap())
    }

    /// Most drivers one scenario may name: `max_drivers`, raised when the inputs still
    /// uncovered, less the dismissals left, outnumber what the scenarios the task may still
    /// add could drive at that rate.
    pub fn drivers_cap(&self) -> usize {
        let to_drive = self
            .prior
            .uncovered(&self.task)
            .len()
            .saturating_sub(self.dismissals_left());
        let slots = self
            .max_total
            .saturating_sub(self.prior.scenarios.len())
            .min(self.max_scenarios.saturating_mul(self.rounds_left.max(1)))
            .max(1);
        self.max_drivers.max(to_drive.div_ceil(slots))
    }

    /// Dismissals the task may still make.
    pub fn dismissals_left(&self) -> usize {
        self.dismissal_cap()
            .saturating_sub(self.prior.dismissed.len())
    }

    /// Whether this round is the last one the agent gets.
    pub fn last_round(&self) -> bool {
        self.rounds_left <= 1
    }

    /// Most open inputs the task may dismiss over all rounds.
    pub fn dismissal_cap(&self) -> usize {
        self.task.open_inputs().len() * self.max_dismissed_percent / 100
    }

    /// Whether `done` may end the search in this round.
    pub fn may_finish(&self) -> bool {
        self.prior.rounds + 1 >= self.min_rounds
    }

    /// Whether an accepted `round` ends the search.
    pub fn ends_search(&self, round: &ScenarioRound) -> bool {
        (round.done && self.may_finish())
            || self.last_round()
            || self.prior.scenarios.len() + round.scenarios.len() >= self.max_total
    }

    /// Whether a dismissal reason points at code: a `file.sol:line` location.
    fn cites_code(reason: &str) -> bool {
        reason.match_indices(".sol:").any(|(i, m)| {
            reason[i + m.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
        })
    }

    pub fn validate(&self, round: &ScenarioRound) -> Problems {
        let mut errors = Vec::new();
        let mut doubts = Vec::new();
        let open: BTreeSet<&str> = self.task.open_inputs().iter().map(|c| c.input.trim()).collect();
        let first = self.prior.rounds == 0;
        if round.scenarios.is_empty() && (first || !round.done) {
            errors.push(if first {
                "`scenarios` is empty: write the routes of this task".to_string()
            } else {
                "`scenarios` is empty and `done` is false: write a route the earlier scenarios do not take, or set `done` when none is left".to_string()
            });
        }
        if round.scenarios.len() > self.max_scenarios {
            errors.push(format!(
                "{} scenarios, at most {} in one round: two scenarios with the same route are one",
                round.scenarios.len(),
                self.max_scenarios
            ));
        }
        let room = self.max_total.saturating_sub(self.prior.scenarios.len());
        if round.scenarios.len() > room {
            errors.push(format!(
                "{} scenarios, but the task has room for {room} more (at most {} in all): keep the routes most likely to break the promise",
                round.scenarios.len(),
                self.max_total
            ));
        }
        let cap = self.moves_cap();
        let mut routes: Vec<(BTreeSet<&str>, String)> = self
            .prior
            .scenarios
            .iter()
            .map(|s| (s.drivers.iter().map(|d| d.trim()).collect(), s.title.clone()))
            .collect();
        for (i, scenario) in round.scenarios.iter().enumerate() {
            let n = i + 1;
            if scenario.title.trim().is_empty() {
                errors.push(format!("scenario {n} has no `title`"));
            }
            if scenario.observe.trim().is_empty() {
                errors.push(format!("scenario {n} has no `observe`: the post-state that shows the cell's promise failing"));
            }
            if scenario.moves.is_empty() {
                errors.push(format!("scenario {n} moves nothing: name the open inputs it sets"));
            }
            if scenario.moves.len() > cap {
                errors.push(format!(
                    "scenario {n} moves {} of the {} open inputs, at most {cap}: list only what its route sets on purpose, its drivers and what they need alongside; every other input keeps the ordinary value the setup gives it. A scenario that sets everything is several routes: split it by driver",
                    scenario.moves.len(),
                    open.len()
                ));
            }
            let mut own: BTreeSet<&str> = BTreeSet::new();
            for m in &scenario.moves {
                let input = m.input.trim();
                if !open.contains(input) {
                    errors.push(format!(
                        "scenario {n} moves `{}`, which is not an open input of the task; copy an entry of the open inputs exactly",
                        m.input
                    ));
                    continue;
                }
                if !own.insert(input) {
                    errors.push(format!("scenario {n} moves `{}` twice; keep one entry", m.input));
                }
                if m.how.trim().is_empty() {
                    errors.push(format!("scenario {n}: `how` of `{}` is empty", m.input));
                }
            }
            let drivers: BTreeSet<&str> = scenario.drivers.iter().map(|d| d.trim()).collect();
            if drivers.is_empty() {
                errors.push(format!(
                    "scenario {n} has no `drivers`: name the open input(s) whose abnormal value its route relies on"
                ));
            }
            if drivers.len() > self.drivers_cap() {
                errors.push(format!(
                    "scenario {n} drives {} inputs, at most {}: a route relies on the few inputs it pushes out of their ordinary range; the others are setup it lists among `moves`",
                    drivers.len(),
                    self.drivers_cap()
                ));
            }
            for d in &drivers {
                if !open.contains(d) {
                    errors.push(format!(
                        "scenario {n} drives `{d}`, which is not an open input of the task; copy an entry of the open inputs exactly"
                    ));
                } else if !own.contains(d) {
                    errors.push(format!(
                        "scenario {n} drives `{d}` but does not move it: add it to `moves` with the abnormal value it takes"
                    ));
                }
            }
            if !drivers.is_empty()
                && let Some((_, title)) = routes.iter().find(|(r, _)| *r == drivers)
            {
                errors.push(format!(
                    "scenario {n} drives the same inputs as the earlier scenario \"{title}\": changing only the setup before the same drivers is the same route. Drive a different input, or a combination none drives; if the mechanism truly differs, add the input that makes it differ to its drivers"
                ));
            }
            routes.push((drivers, scenario.title.clone()));
            if scenario.sequence.is_empty() {
                errors.push(format!("scenario {n} has no `sequence`: the calls that reach the post-state"));
            }
            for step in &scenario.sequence {
                if self
                    .functions
                    .iter()
                    .any(|f| f.contract == step.contract && f.function == step.function)
                {
                    continue;
                }
                if self
                    .exposed
                    .contains(&(step.contract.clone(), step.function.clone()))
                {
                    doubts.push(format!(
                        "scenario {n} calls {}.{}, which is not among the functions listed for this task. If the sequence needs it, keep it with the step's `intention` saying why; otherwise call a listed function",
                        step.contract, step.function
                    ));
                } else {
                    errors.push(format!(
                        "scenario {n} calls {}.{}, which is not a function of the project; copy `contract` and `function` from the listing or the code",
                        step.contract, step.function
                    ));
                }
            }
        }
        if round.done && !self.may_finish() {
            errors.push(format!(
                "`done` is true in round {}, but the search runs at least {} rounds: a later round is shown these routes and looks for the ones they miss. Set `done` false",
                self.prior.rounds + 1,
                self.min_rounds
            ));
        }
        let dismissed = self.prior.dismissed.len() + round.dismissed.len();
        let dismissal_cap = self.dismissal_cap();
        if dismissed > dismissal_cap {
            errors.push(format!(
                "{dismissed} open inputs dismissed over all rounds, at most {dismissal_cap} of the {}: an input is dismissed only when a check fixes every value it can take. Make the others drivers: what does the function do when this input is zero, the maximum, stale, foreign, or moved between two calls?",
                open.len()
            ));
        }
        let driven: BTreeSet<&str> = routes.iter().flat_map(|(r, _)| r.iter().copied()).collect();
        for d in &round.dismissed {
            let input = d.input.trim();
            if !open.contains(input) {
                errors.push(format!(
                    "`dismissed` names `{}`, which is not an open input of the task; copy an entry of the open inputs exactly",
                    d.input
                ));
            } else if driven.contains(input) {
                errors.push(format!(
                    "`dismissed` names `{}`, which a scenario drives; keep one of the two",
                    d.input
                ));
            }
            if d.reason.trim().is_empty() {
                errors.push(format!(
                    "`dismissed` gives no reason for `{}`: name the check that fixes every value it can take",
                    d.input
                ));
            } else if !Self::cites_code(&d.reason) {
                errors.push(format!(
                    "`dismissed` reason for `{}` cites no code: name the check that fixes every value it can take, with its location (`Contract.function`, file:line). That ordinary values keep the promise is no reason: the routes are about the values that are not ordinary",
                    d.input
                ));
            }
        }
        if self.ends_search(round) {
            let mut after = self.prior.clone();
            after.absorb(round.clone());
            let left: Vec<String> = after
                .uncovered(&self.task)
                .iter()
                .map(|c| format!("`{}`", c.input))
                .collect();
            if !left.is_empty() {
                errors.push(format!(
                    "{} open input(s) neither drive a scenario nor are dismissed: {}. This submission ends the search, so make each the driver of a route, or dismiss it with the reason no value of it can break the promise",
                    left.len(),
                    left.join(", ")
                ));
            }
        }
        Problems { errors, doubts }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use evolve_knowdit_project::ExtentRelation;
    use evolve_knowdit_types::{
        BoundInput, CallStep, ConsumedInput, DismissedInput, FunctionRef, InputKind, Scenario,
        ScenarioMove, TaskCell,
    };

    fn validator() -> UnitsValidator {
        let consumed = |input: &str| ConsumedInput {
            input: input.to_string(),
            kind: InputKind::Parameter,
            decided_by: "the caller".to_string(),
        };
        UnitsValidator {
            task: VerificationTask {
                id: "A1xP1".to_string(),
                title: "t".to_string(),
                cells: vec![TaskCell {
                    cell: CellRef {
                        subject_id: "A1".to_string(),
                        property_id: "P1".to_string(),
                    },
                    violation: "v".to_string(),
                }],
                function: Some(FunctionRef {
                    contract: "Vault".to_string(),
                    function: "withdraw".to_string(),
                }),
                claim: "c".to_string(),
                consumes: vec![consumed("shares"), consumed("receiver"), consumed("owner")],
                binds: vec![BoundInput {
                    input: "shares".to_string(),
                    check: "allowance".to_string(),
                    fixes: "the caller's own allowance".to_string(),
                }],
                setup: String::new(),
                sequence: Vec::new(),
                violation_condition: String::new(),
            },
            functions: vec![ExtentFunction {
                contract: "Vault".to_string(),
                function: "withdraw".to_string(),
                signature: "function withdraw(uint256,address,address)".to_string(),
                line: 1,
                read_only: false,
                relation: ExtentRelation::Declared,
            }],
            exposed: [("Vault", "withdraw"), ("Vault", "sweep")]
                .iter()
                .map(|(c, f)| (c.to_string(), f.to_string()))
                .collect(),
            prior: ScenarioSet::default(),
            max_scenarios: 2,
            max_total: 3,
            max_drivers: 1,
            max_moves_percent: 50,
            min_moves_cap: 1,
            min_rounds: 2,
            max_dismissed_percent: 50,
            rounds_left: 3,
        }
    }

    fn scenario(drivers: &[&str], moves: &[&str], function: &str) -> Scenario {
        Scenario {
            title: format!("drive {}", drivers.join("+")),
            drivers: drivers.iter().map(|d| d.to_string()).collect(),
            moves: moves
                .iter()
                .map(|i| ScenarioMove {
                    input: i.to_string(),
                    how: "moved".to_string(),
                })
                .collect(),
            sequence: vec![CallStep {
                caller: "unprivileged caller".to_string(),
                contract: "Vault".to_string(),
                function: function.to_string(),
                intention: "i".to_string(),
            }],
            observe: "o".to_string(),
        }
    }

    fn round(scenarios: Vec<Scenario>) -> ScenarioRound {
        ScenarioRound {
            scenarios,
            ..ScenarioRound::default()
        }
    }

    #[test]
    fn a_route_drives_few_open_inputs_and_moves_only_what_it_sets() {
        let v = validator();
        let ok = v.validate(&round(vec![scenario(&["receiver"], &["receiver"], "withdraw")]));
        assert!(ok.errors.is_empty() && ok.doubts.is_empty(), "{ok:?}");
        let everything = v.validate(&round(vec![scenario(&["receiver"], &["receiver", "owner"], "withdraw")]));
        assert!(everything.errors.iter().any(|e| e.contains("split it by driver")));
        let undriven = v.validate(&round(vec![scenario(&[], &["receiver"], "withdraw")]));
        assert!(undriven.errors.iter().any(|e| e.contains("no `drivers`")));
        let unmoved_driver = v.validate(&round(vec![scenario(&["owner"], &["receiver"], "withdraw")]));
        assert!(unmoved_driver.errors.iter().any(|e| e.contains("does not move it")));
        let bound = v.validate(&round(vec![scenario(&["shares"], &["shares"], "withdraw")]));
        assert!(bound.errors.iter().any(|e| e.contains("not an open input")));
        let same = v.validate(&round(vec![
            scenario(&["owner"], &["owner"], "withdraw"),
            scenario(&["owner"], &["owner"], "withdraw"),
        ]));
        assert!(same.errors.iter().any(|e| e.contains("same route")));
        // A project function outside the listing is questioned, not refused.
        let unlisted = v.validate(&round(vec![scenario(&["owner"], &["owner"], "sweep")]));
        assert!(unlisted.errors.is_empty(), "{unlisted:?}");
        assert!(unlisted.doubts.iter().any(|d| d.contains("not among the functions listed")));
        let unknown = v.validate(&round(vec![scenario(&["owner"], &["owner"], "nosuch")]));
        assert!(unknown.errors.iter().any(|e| e.contains("not a function of the project")));
    }

    #[test]
    fn a_route_may_drive_more_inputs_when_the_rounds_left_could_not_cover_them_otherwise() {
        let mut v = validator();
        v.max_scenarios = 1;
        v.max_dismissed_percent = 0;
        v.min_moves_cap = 1;
        let both = round(vec![scenario(&["receiver", "owner"], &["receiver", "owner"], "withdraw")]);
        assert_eq!(v.drivers_cap(), 1);
        assert!(v.validate(&both).errors.iter().any(|e| e.contains("at most 1")));
        v.rounds_left = 1;
        assert_eq!(v.drivers_cap(), 2);
        assert_eq!(v.moves_cap(), 2);
        let last = v.validate(&both);
        assert!(last.errors.is_empty(), "{last:?}");
    }

    #[test]
    fn the_round_that_ends_the_search_leaves_every_open_input_driven_or_dismissed() {
        let mut v = validator();
        let first = round(vec![scenario(&["receiver"], &["receiver"], "withdraw")]);
        assert!(v.validate(&first).errors.is_empty());
        let mut too_soon = first.clone();
        too_soon.dismissed = vec![DismissedInput {
            input: "owner".to_string(),
            reason: "fixed by the allowance check, Vault.withdraw (src/Vault.sol:42)".to_string(),
        }];
        too_soon.done = true;
        assert!(v.validate(&too_soon).errors.iter().any(|e| e.contains("at least 2 rounds")));
        assert!(!v.ends_search(&too_soon));
        v.prior.absorb(first);
        // A later round may not repeat a route, nor stop with an input left.
        let repeat = v.validate(&round(vec![scenario(&["receiver"], &["receiver"], "withdraw")]));
        assert!(repeat.errors.iter().any(|e| e.contains("same route")));
        let early = v.validate(&ScenarioRound {
            done: true,
            ..ScenarioRound::default()
        });
        assert!(early.errors.iter().any(|e| e.contains("`owner`")));
        let vague = v.validate(&ScenarioRound {
            dismissed: vec![DismissedInput {
                input: "owner".to_string(),
                reason: "with ordinary values the promise holds".to_string(),
            }],
            done: true,
            ..ScenarioRound::default()
        });
        assert!(vague.errors.iter().any(|e| e.contains("cites no code")));
        let dismissed = v.validate(&ScenarioRound {
            dismissed: vec![DismissedInput {
                input: "owner".to_string(),
                reason: "fixed to msg.sender by Vault.withdraw (src/Vault.sol:42)".to_string(),
            }],
            done: true,
            ..ScenarioRound::default()
        });
        assert!(dismissed.errors.is_empty(), "{dismissed:?}");
        v.max_dismissed_percent = 0;
        let capped = v.validate(&ScenarioRound {
            dismissed: vec![DismissedInput {
                input: "owner".to_string(),
                reason: "fixed to msg.sender by Vault.withdraw (src/Vault.sol:42)".to_string(),
            }],
            done: true,
            ..ScenarioRound::default()
        });
        assert!(capped.errors.iter().any(|e| e.contains("at most 0")));
        v.max_dismissed_percent = 50;
        let idle = v.validate(&ScenarioRound::default());
        assert!(idle.errors.iter().any(|e| e.contains("`done` is false")));
        // The last round, or the one that fills the task, also ends the search.
        v.rounds_left = 1;
        let last = v.validate(&round(vec![scenario(&["owner"], &["owner"], "withdraw")]));
        assert!(last.errors.is_empty(), "{last:?}");
        v.rounds_left = 3;
        v.max_total = 2;
        let full = v.validate(&round(vec![scenario(&["owner"], &["owner"], "withdraw")]));
        assert!(full.errors.is_empty(), "{full:?}");
        let over = v.validate(&round(vec![
            scenario(&["owner"], &["owner"], "withdraw"),
            scenario(&["receiver", "owner"], &["owner"], "withdraw"),
        ]));
        assert!(over.errors.iter().any(|e| e.contains("room for 1 more")));
    }
}
