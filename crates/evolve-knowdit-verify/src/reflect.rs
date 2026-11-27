use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use color_eyre::eyre::{Result, WrapErr, eyre};
use evolve_knowdit_agent::{RunBudget, RunEnd, RunRequest};
use evolve_knowdit_project::ProjectTools;
use evolve_knowdit_types::{
    CellRef, CoverageMatrix, JsonStore, Obligation, Property, ScopeContext, StaticAssessment,
    StaticClass, StaticPass, StaticReflection, StaticReviews, StaticVerdict, Subject,
};
use llmy::agent::{LLMYError, tool::Tool};
use llmy::client::client::LLM;
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;

use crate::prompts::ReflectionPrompt;

trait ReviewSubmission: DeserializeOwned + JsonSchema + Clone + Debug + Send + Sync + 'static {
    const NAME: &'static str;
    const DESCRIPTION: &'static str;
    fn validate(&self) -> Result<()>;
}

impl ReviewSubmission for StaticVerdict {
    const NAME: &'static str = "emit_static_verdict";
    const DESCRIPTION: &'static str = "Submit the source-based classification, rationale and supporting source or document locations.";
    fn validate(&self) -> Result<()> {
        if self.rationale.trim().is_empty() || self.evidence.trim().is_empty() {
            return Err(eyre!(
                "supply the reasoning and the source locations it rests on"
            ));
        }
        if matches!(
            self.class,
            StaticClass::ExpectedViolation | StaticClass::OutOfScope
        ) && self
            .ruled_out_claim
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            return Err(eyre!("give the project rule that rules out this claim"));
        }
        Ok(())
    }
}

impl ReviewSubmission for StaticAssessment {
    const NAME: &'static str = "emit_static_assessment";
    const DESCRIPTION: &'static str =
        "Submit the client-facing finding and the source-supported reason for its severity.";
    fn validate(&self) -> Result<()> {
        let f = &self.finding;
        for (key, value) in [
            ("title", &f.title),
            ("location", &f.location),
            ("root_cause", &f.root_cause),
            ("description", &f.description),
            ("impact", &f.impact),
            ("recommendation", &f.recommendation),
            ("severity_reason", &self.severity_reason),
        ] {
            if value.trim().is_empty() {
                return Err(eyre!("{key} must be filled"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct SubmitReview<T> {
    accepted: Arc<AtomicBool>,
    value: Arc<Mutex<Option<T>>>,
}

impl<T: ReviewSubmission> Tool for SubmitReview<T> {
    type ARGUMENTS = T;
    const NAME: &'static str = T::NAME;
    const DESCRIPTION: Option<&'static str> = Some(T::DESCRIPTION);

    async fn invoke(&self, value: T) -> Result<String, LLMYError> {
        if let Err(error) = value.validate() {
            return Ok(format!("rejected: {error}"));
        }
        *self.value.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
        self.accepted.store(true, Ordering::SeqCst);
        Ok("accepted".to_string())
    }
}

#[derive(Serialize)]
struct ReflectionInput<'a> {
    obligation: &'a Obligation,
    subject: &'a Subject,
    property: &'a Property,
    scope_snapshot: &'a str,
    engagement: &'a ScopeContext,
}

struct ReviewJob {
    cell: CellRef,
    prompt: String,
    digest: String,
    path: PathBuf,
    /// The passes a resumed review already completed; its remaining follow-ups run on top.
    existing: Option<StaticReflection>,
}

impl ReviewJob {
    fn new(
        matrix: &CoverageMatrix,
        obligation: &Obligation,
        scope: &ScopeContext,
        store: &JsonStore,
        source_digest: &[u8],
    ) -> Result<Self> {
        let cell = &obligation.cell;
        let prompt = serde_json::to_string_pretty(&ReflectionInput {
            obligation,
            subject: matrix
                .subjects
                .get(&cell.subject_id)
                .ok_or_else(|| eyre!("missing subject for {cell}"))?,
            property: matrix
                .properties
                .get(&cell.property_id)
                .ok_or_else(|| eyre!("missing property for {cell}"))?,
            scope_snapshot: &matrix.scope_snapshot,
            engagement: scope,
        })?;
        // The review instructions are part of the input: a saved review written under different
        // instructions is stale.
        let mut hash = Sha256::new();
        hash.update(source_digest);
        hash.update(ReflectionPrompt::verdict(scope).as_bytes());
        hash.update(ReflectionPrompt::severity().as_bytes());
        hash.update(ReflectionPrompt::followup("", "").as_bytes());
        hash.update(prompt.as_bytes());
        // Matrix ids come from model submissions. Keep the filename independent of their syntax.
        let filename = format!("{:x}.json", Sha256::digest(serde_json::to_vec(cell)?));
        Ok(Self {
            cell: cell.clone(),
            prompt,
            digest: format!("{:x}", hash.finalize()),
            path: store.layout.reflections_dir.join(filename),
            existing: None,
        })
    }

    async fn saved(&self, store: &JsonStore) -> Result<Option<StaticReflection>> {
        let Some(record) = store.read_optional::<StaticReflection>(&self.path).await? else {
            return Ok(None);
        };
        if record.cell != self.cell || record.input_digest != self.digest {
            return Ok(None);
        }
        for (verdict, assessment) in record.passes() {
            verdict.validate()?;
            if (verdict.class == StaticClass::ValidFinding) != assessment.is_some() {
                return Err(eyre!(
                    "{}: inconsistent saved verdict and assessment",
                    self.cell
                ));
            }
            if let Some(assessment) = assessment {
                assessment.validate()?;
            }
        }
        Ok(Some(record))
    }
}

pub struct StaticReflector {
    pub tools: ProjectTools,
    pub scope: ScopeContext,
    pub store: JsonStore,
    pub llm: LLM,
    pub budget: RunBudget,
    pub retries: usize,
    pub concurrency: usize,
    /// Further passes per cell after one that settled a violation or an exclusion, each
    /// looking for a violation the earlier passes do not cover.
    pub followups: usize,
}

impl StaticReflector {
    async fn grade<T: ReviewSubmission>(
        &self,
        cell: &CellRef,
        system: &str,
        user: &str,
    ) -> Result<T> {
        for attempt in 0..=self.retries {
            let submit = SubmitReview::<T> {
                accepted: Arc::default(),
                value: Arc::default(),
            };
            let mut tools = self.tools.tool_box();
            tools.add_tool(submit.clone());
            let request = RunRequest {
                label: format!("{}-{cell}#{attempt}", T::NAME),
                system_prompt: system.to_owned(),
                user_prompt: user.to_owned(),
                nudge: format!("Submit your review with {}.", T::NAME),
                tools,
                debug_prefix: format!("reflect-{}-{}", cell.key(), T::NAME),
                settings: None,
                checkpoint: None,
                cache_system_prompt: false,
            };
            match self.budget.run(&self.llm, request, &submit.accepted).await {
                Ok(report) if report.end == RunEnd::Submitted => {
                    return submit
                        .value
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .ok_or_else(|| eyre!("{cell}: empty accepted submission"));
                }
                Err(error) if attempt == self.retries => {
                    return Err(error).wrap_err_with(|| format!("{cell}: {}", T::NAME));
                }
                Err(error) => tracing::warn!("{cell}: {} failed: {error:#}", T::NAME),
                Ok(_) => {}
            }
        }
        Err(eyre!("{cell}: no accepted {} submission", T::NAME))
    }

    /// One pass: the verdict, then the assessment when it confirms a violation.
    async fn pass(&self, cell: &CellRef, user: &str) -> Result<StaticPass> {
        let verdict = self
            .grade::<StaticVerdict>(cell, &ReflectionPrompt::verdict(&self.scope), user)
            .await?;
        let assessment = if verdict.class == StaticClass::ValidFinding {
            let user = format!(
                "{user}\n\nAccepted static verdict:\n{}",
                serde_json::to_string_pretty(&verdict)?
            );
            Some(
                self.grade(cell, &ReflectionPrompt::severity(), &user)
                    .await?,
            )
        } else {
            None
        };
        Ok(StaticPass {
            verdict,
            assessment,
        })
    }

    /// Runs the passes the cell still needs, saving the record after each so an interrupted
    /// review resumes from its last completed pass.
    async fn review(&self, job: ReviewJob) -> Result<StaticReflection> {
        let mut record = match job.existing {
            Some(record) => record,
            None => {
                let first = self.pass(&job.cell, &job.prompt).await?;
                let record = StaticReflection {
                    cell: job.cell.clone(),
                    input_digest: job.digest.clone(),
                    verdict: first.verdict,
                    assessment: first.assessment,
                    followups: Vec::new(),
                };
                self.store.write(&job.path, &record).await?;
                record
            }
        };
        while !record.is_complete(self.followups) {
            let user =
                ReflectionPrompt::followup(&job.prompt, &ReflectionPrompt::settled(&record));
            let next = self.pass(&job.cell, &user).await?;
            record.followups.push(next);
            self.store.write(&job.path, &record).await?;
        }
        Ok(record)
    }

    /// Saved reviews with all `followups` passes, and the jobs of every other obligation: a
    /// partial review resumes from its saved passes.
    async fn saved_and_pending(
        tools: &ProjectTools,
        scope: &ScopeContext,
        store: &JsonStore,
        matrix: &CoverageMatrix,
        followups: usize,
    ) -> Result<(StaticReviews, Vec<ReviewJob>)> {
        let files: BTreeSet<_> = tools
            .index
            .readable
            .graph()
            .modules
            .values()
            .map(|m| &m.file)
            .collect();
        let mut source = Sha256::new();
        for path in files {
            let content = tokio::fs::read(tools.index.root.join(path))
                .await
                .wrap_err_with(|| format!("reading {} for static reflection", path.display()))?;
            source.update(Sha256::digest(path.as_os_str().as_encoded_bytes()));
            source.update(Sha256::digest(content));
        }
        let source = source.finalize();
        let mut records = BTreeMap::new();
        let mut pending = Vec::new();
        for obligation in &matrix.obligations {
            let mut job = ReviewJob::new(matrix, obligation, scope, store, &source)?;
            match job.saved(store).await? {
                Some(record) if record.is_complete(followups) => {
                    records.insert(record.cell.clone(), record);
                }
                saved => {
                    job.existing = saved;
                    pending.push(job);
                }
            }
        }
        Ok((records, pending))
    }

    /// Missing or stale reviews stay pending when re-rendering a report; a saved review counts
    /// with the passes it has.
    pub async fn load(
        tools: &ProjectTools,
        scope: &ScopeContext,
        store: &JsonStore,
        matrix: &CoverageMatrix,
    ) -> Result<StaticReviews> {
        let (records, _) = Self::saved_and_pending(tools, scope, store, matrix, 0).await?;
        Ok(records)
    }

    pub async fn run(self: Arc<Self>, matrix: &CoverageMatrix) -> Result<StaticReviews> {
        let (mut records, pending) =
            Self::saved_and_pending(&self.tools, &self.scope, &self.store, matrix, self.followups)
                .await?;
        let mut pending = pending.into_iter();
        let mut jobs = JoinSet::new();
        let mut failures = Vec::new();
        loop {
            while jobs.len() < self.concurrency.max(1) {
                let Some(job) = pending.next() else { break };
                let reflector = self.clone();
                jobs.spawn(async move { reflector.review(job).await });
            }
            match jobs.join_next().await {
                Some(Ok(Ok(record))) => {
                    records.insert(record.cell.clone(), record);
                }
                Some(Ok(Err(error))) => failures.push(format!("{error:#}")),
                Some(Err(error)) => failures.push(error.to_string()),
                None => break,
            }
        }
        if !failures.is_empty() {
            return Err(eyre!(
                "{} static review(s) failed; completed cells were saved. {}",
                failures.len(),
                failures.join("\n")
            ));
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(class: StaticClass) -> StaticVerdict {
        StaticVerdict {
            class,
            rationale: "The supplied premise conflicts with the implementation.".to_owned(),
            evidence: "src/Display.sol:2".to_owned(),
            ruled_out_claim: None,
        }
    }

    #[test]
    fn exclusions_require_a_rule_but_unresolved_premises_do_not() {
        for class in [StaticClass::ExpectedViolation, StaticClass::OutOfScope] {
            let mut decision = verdict(class);
            assert!(decision.validate().is_err());
            decision.ruled_out_claim = Some("The cited policy explicitly permits rounding.".into());
            assert!(decision.validate().is_ok());
        }
        assert!(
            verdict(StaticClass::IncompleteSpecification)
                .validate()
                .is_ok()
        );
        let mut ungrounded = verdict(StaticClass::ValidFinding);
        ungrounded.evidence.clear();
        assert!(ungrounded.validate().is_err());
    }

    #[tokio::test]
    async fn resume_requires_matching_inputs_and_a_complete_review() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("morax-reflection-test-{}", std::process::id()));
        let store = JsonStore::new(root.clone());
        let cell = CellRef {
            subject_id: "MOD01".into(),
            property_id: "P01".into(),
        };
        let job = ReviewJob {
            cell: cell.clone(),
            digest: "current".into(),
            prompt: String::new(),
            path: root.join("review.json"),
            existing: None,
        };
        let mut record = StaticReflection {
            cell,
            input_digest: "old".into(),
            verdict: verdict(StaticClass::IncompleteSpecification),
            assessment: None,
            followups: Vec::new(),
        };
        store.write(&job.path, &record).await?;
        assert!(job.saved(&store).await?.is_none());
        record.input_digest = job.digest.clone();
        store.write(&job.path, &record).await?;
        assert!(job.saved(&store).await?.is_some());
        record.verdict.class = StaticClass::ValidFinding;
        store.write(&job.path, &record).await?;
        assert!(job.saved(&store).await.is_err());
        tokio::fs::remove_dir_all(root).await?;
        Ok(())
    }
}
