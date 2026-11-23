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

/// A complete cell review. Only a confirmed verdict carries an assessment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticReflection {
    pub cell: CellRef,
    pub input_digest: String,
    pub verdict: StaticVerdict,
    pub assessment: Option<StaticAssessment>,
}

pub type StaticReviews = std::collections::BTreeMap<CellRef, StaticReflection>;
