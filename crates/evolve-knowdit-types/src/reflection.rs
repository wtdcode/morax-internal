use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{CellRef, FindingDraft};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum StaticClass {
    ValidFinding,
    ExpectedViolation,
    OutOfScope,
    IncompleteSpecification,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StaticVerdict {
    pub class: StaticClass,
    /// The violating condition derived from source, or why the implementation keeps the
    /// obligation or the violation is ruled out.
    pub rationale: String,
    /// Source or engagement document location(s) supporting this decision.
    pub evidence: String,
    /// The reusable project rule behind ExpectedViolation or OutOfScope.
    pub ruled_out_claim: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StaticAssessment {
    pub finding: FindingDraft,
    /// Bounds, prerequisites and recovery options supporting the assigned severity.
    pub severity_reason: String,
}

/// One review pass over a cell. Only a confirmed verdict carries an assessment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticPass {
    pub verdict: StaticVerdict,
    pub assessment: Option<StaticAssessment>,
}

/// A complete cell review: the first pass, then the follow-up passes that each look for a
/// violation the earlier passes did not settle. A cell keeps several violations this way
/// instead of the first one found hiding the others.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticReflection {
    pub cell: CellRef,
    pub input_digest: String,
    pub verdict: StaticVerdict,
    pub assessment: Option<StaticAssessment>,
    #[serde(default)]
    pub followups: Vec<StaticPass>,
}

impl StaticReflection {
    /// Every pass in order, the first one included.
    pub fn passes(&self) -> Vec<(&StaticVerdict, Option<&StaticAssessment>)> {
        std::iter::once((&self.verdict, self.assessment.as_ref()))
            .chain(
                self.followups
                    .iter()
                    .map(|p| (&p.verdict, p.assessment.as_ref())),
            )
            .collect()
    }

    /// The confirmed violations of the cell, one per passing review, in pass order.
    pub fn findings(&self) -> Vec<(&StaticVerdict, &StaticAssessment)> {
        self.passes()
            .into_iter()
            .filter(|(v, _)| v.class == StaticClass::ValidFinding)
            .filter_map(|(v, a)| a.map(|a| (v, a)))
            .collect()
    }

    /// The cell's overall class: violated when any pass confirmed a violation, otherwise the
    /// first pass's class.
    pub fn class(&self) -> StaticClass {
        if self
            .passes()
            .iter()
            .any(|(v, _)| v.class == StaticClass::ValidFinding)
        {
            StaticClass::ValidFinding
        } else {
            self.verdict.class
        }
    }

    /// Done when `followups` follow-up passes ran, or the last pass found the guarantee kept:
    /// a pass that settles nothing new leaves nothing for a further one to exclude.
    pub fn is_complete(&self, followups: usize) -> bool {
        let last = self
            .followups
            .last()
            .map(|p| &p.verdict)
            .unwrap_or(&self.verdict);
        last.class == StaticClass::IncompleteSpecification || self.followups.len() >= followups
    }
}

pub type StaticReviews = std::collections::BTreeMap<CellRef, StaticReflection>;

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(class: StaticClass) -> StaticPass {
        StaticPass {
            verdict: StaticVerdict {
                class,
                rationale: "r".to_string(),
                evidence: "e".to_string(),
                ruled_out_claim: None,
            },
            assessment: None,
        }
    }

    #[test]
    fn follow_ups_stop_at_the_limit_or_at_a_pass_that_settles_nothing() {
        let first = pass(StaticClass::OutOfScope);
        let mut record = StaticReflection {
            cell: CellRef {
                subject_id: "MOD01".to_string(),
                property_id: "P01".to_string(),
            },
            input_digest: String::new(),
            verdict: first.verdict,
            assessment: None,
            followups: Vec::new(),
        };
        assert!(record.is_complete(0));
        assert!(!record.is_complete(2));
        record.followups.push(pass(StaticClass::ExpectedViolation));
        assert!(!record.is_complete(2));
        record
            .followups
            .push(pass(StaticClass::IncompleteSpecification));
        assert!(record.is_complete(5));
        assert_eq!(record.class(), StaticClass::OutOfScope);
        record.verdict.class = StaticClass::IncompleteSpecification;
        record.followups.clear();
        assert!(record.is_complete(3));
    }
}
