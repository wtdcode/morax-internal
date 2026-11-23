use evolve_knowdit_types::{
    EvidenceKind, Finding, StaticClass, StaticReviews, VerdictClass, VerificationRecord,
};

/// Extracts findings from the records whose verdict is `ValidFinding`.
pub struct FindingCollector;

impl FindingCollector {
    pub fn collect(records: &[VerificationRecord]) -> Vec<Finding> {
        let mut out = Vec::new();
        for record in records {
            let Some(verdict) = &record.verdict else {
                continue;
            };
            if verdict.class != VerdictClass::ValidFinding {
                continue;
            }
            let Some(draft) = &verdict.finding else {
                continue;
            };
            let evidence_tail = record
                .runs
                .iter()
                .rev()
                .find(|r| r.violated)
                .map(|r| {
                    let t = &r.stdout_tail;
                    if t.len() > 3000 {
                        let mut start = t.len() - 3000;
                        while start < t.len() && !t.is_char_boundary(start) {
                            start += 1;
                        }
                        t[start..].to_string()
                    } else {
                        t.clone()
                    }
                })
                .unwrap_or_default();
            out.push(Finding {
                evidence_kind: EvidenceKind::Execution,
                id: format!("F-{:03}", out.len() + 1),
                task_key: record.task_key.clone(),
                cells: record.task.cells.iter().map(|c| c.cell.clone()).collect(),
                draft: draft.clone(),
                verdict_rationale: verdict.rationale.clone(),
                harness_path: record.harness_path.clone(),
                evidence_tail,
                updated_claim: record.updated_claim.as_ref().map(|c| c.claim.clone()),
            });
        }
        out
    }

    pub fn from_static(reviews: &StaticReviews) -> Vec<Finding> {
        let mut findings = Vec::new();
        for review in reviews.values() {
            let Some(assessment) = &review.assessment else {
                continue;
            };
            if review.verdict.class != StaticClass::ValidFinding {
                continue;
            }
            findings.push(Finding {
                id: format!("F-{:03}", findings.len() + 1),
                evidence_kind: EvidenceKind::StaticSource,
                task_key: review.cell.key(),
                cells: vec![review.cell.clone()],
                draft: assessment.finding.clone(),
                verdict_rationale: format!(
                    "{}\n\nSeverity: {}",
                    review.verdict.rationale, assessment.severity_reason
                ),
                harness_path: None,
                evidence_tail: review.verdict.evidence.clone(),
                updated_claim: None,
            });
        }
        findings
    }
}
