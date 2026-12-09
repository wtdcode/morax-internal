use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use clap::Args;
use color_eyre::eyre::{Result, eyre};
use evolve_knowdit_agent::{RunBudget, RunEnd, RunRequest};
use evolve_knowdit_project::ProjectTools;
use evolve_knowdit_types::{Finding, FindingCluster, ScopeContext};
use llmy::agent::LLMYError;
use llmy::agent::tool::Tool;
use llmy::client::client::LLM;
use llmy::client::settings::LLMSettings;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::prompts::MergePrompt;

/// Report-stage knobs, flattened into the CLI.
#[derive(Args, Clone, Debug)]
pub struct MergeArgs {
    /// Agent step budget for clustering the findings.
    #[arg(long = "merge-max-steps", default_value_t = 40)]
    pub merge_max_steps: usize,
    #[arg(long = "merge-max-nudges", default_value_t = 3)]
    pub merge_max_nudges: usize,
    /// Fresh agent attempts when a run ends without an accepted submission.
    #[arg(long = "merge-agent-retries", default_value_t = 2)]
    pub merge_agent_retries: usize,
    /// Most findings one merge agent clusters at once. More are batched by cited function,
    /// and the batches' clusters are joined in further passes.
    #[arg(long = "merge-batch-findings", default_value_t = 120)]
    pub merge_batch_findings: usize,
    #[arg(long = "merge-debug-prefix", default_value = "merge")]
    pub merge_debug_prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ClustersPayload {
    /// Every finding id in exactly one cluster.
    pub clusters: Vec<FindingCluster>,
}

/// The merge agent's submit tool: checks that the clusters partition the findings, stores
/// them and raises `accepted`.
#[derive(Debug, Clone)]
pub struct SubmitClustersTool {
    pub finding_ids: Vec<String>,
    pub accepted: Arc<AtomicBool>,
    pub value: Arc<Mutex<Option<Vec<FindingCluster>>>>,
}

impl Tool for SubmitClustersTool {
    type ARGUMENTS = ClustersPayload;
    const NAME: &str = "submit_clusters";
    const DESCRIPTION: Option<&str> = Some(
        "Submit the clustering of the findings by root cause: every finding id in exactly one cluster, each cluster with its representative and a one-line root cause. The user message shows the exact payload shape. A rejected submission returns the problems to fix, an accepted one ends the run.",
    );

    async fn invoke(&self, args: ClustersPayload) -> Result<String, LLMYError> {
        let clusters = args.clusters;
        let errors = FindingCluster::structural_errors(&clusters, &self.finding_ids);
        if !errors.is_empty() {
            return Ok(format!(
                "rejected: {} problem(s). Fix all of them and call submit_clusters again with the whole payload.\n- {}",
                errors.len(),
                errors.join("\n- ")
            ));
        }
        let count = clusters.len();
        *self.value.lock().unwrap_or_else(|p| p.into_inner()) = Some(clusters);
        self.accepted.store(true, Ordering::SeqCst);
        Ok(format!("accepted: {count} cluster(s)"))
    }
}

/// One entry the merge agent sees: a finding, or in a joining pass a cluster an earlier pass
/// formed, shown through its representative with the cluster's root cause.
#[derive(Debug, Clone)]
struct MergeEntry {
    finding: Finding,
    cluster: FindingCluster,
}

impl MergeEntry {
    fn single(finding: &Finding) -> Self {
        Self {
            finding: finding.clone(),
            cluster: FindingCluster {
                representative: finding.id.clone(),
                members: vec![finding.id.clone()],
                root_cause: finding.draft.root_cause.clone(),
            },
        }
    }

    /// The entries an accepted clustering of `batch` forms: each cluster's entries joined.
    fn join(batch: &[MergeEntry], clusters: Vec<FindingCluster>) -> Result<Vec<MergeEntry>> {
        let by_id: BTreeMap<&str, &MergeEntry> =
            batch.iter().map(|e| (e.finding.id.as_str(), e)).collect();
        let entry = |id: &str| {
            by_id
                .get(id)
                .copied()
                .ok_or_else(|| eyre!("merge: accepted cluster names unknown entry {id}"))
        };
        clusters
            .into_iter()
            .map(|c| {
                let representative = entry(&c.representative)?;
                let mut members = Vec::new();
                for id in &c.members {
                    let e = entry(id)?;
                    members.extend(e.cluster.members.iter().cloned());
                }
                let mut finding = representative.finding.clone();
                finding.draft.root_cause = c.root_cause.clone();
                Ok(MergeEntry {
                    finding,
                    cluster: FindingCluster {
                        representative: representative.cluster.representative.clone(),
                        members,
                        root_cause: c.root_cause,
                    },
                })
            })
            .collect()
    }

    /// Batches of at most `size` entries, keeping the entries that cite one function together
    /// unless they alone exceed `size`.
    fn batches(entries: &[MergeEntry], size: usize) -> Vec<Vec<MergeEntry>> {
        let size = size.max(1);
        if entries.len() <= size {
            return vec![entries.to_vec()];
        }
        let mut groups: BTreeMap<&str, Vec<&MergeEntry>> = BTreeMap::new();
        for e in entries {
            groups
                .entry(e.finding.cited_function())
                .or_default()
                .push(e);
        }
        let mut batches = Vec::new();
        let mut current: Vec<MergeEntry> = Vec::new();
        for group in groups.into_values() {
            if !current.is_empty() && current.len() + group.len() > size {
                batches.push(std::mem::take(&mut current));
            }
            for chunk in group.chunks(size) {
                if !current.is_empty() && current.len() + chunk.len() > size {
                    batches.push(std::mem::take(&mut current));
                }
                current.extend(chunk.iter().map(|e| (*e).clone()));
            }
        }
        if !current.is_empty() {
            batches.push(current);
        }
        batches
    }
}

/// Clusters the valid findings by root cause with an agent that can read the project.
pub struct FindingMerger {
    pub tools: ProjectTools,
    pub scope: ScopeContext,
    pub budget: RunBudget,
    pub retries: usize,
    pub batch_findings: usize,
    pub debug_prefix: String,
    pub llm: LLM,
    pub settings: Option<LLMSettings>,
}

impl FindingMerger {
    /// Clusters `findings` in batches of at most `batch_findings`, then joins the batches'
    /// clusters in further passes until one batch holds them all or a pass joins nothing.
    pub async fn merge(&self, findings: &[Finding]) -> Result<Vec<FindingCluster>> {
        if findings.is_empty() {
            return Ok(Vec::new());
        }
        let mut entries: Vec<MergeEntry> = findings.iter().map(MergeEntry::single).collect();
        let mut pass = 0;
        loop {
            let batches = MergeEntry::batches(&entries, self.batch_findings);
            let joining = pass > 0;
            let mut next = Vec::new();
            for (i, batch) in batches.iter().enumerate() {
                let clusters = self
                    .cluster(batch, joining, &format!("p{pass}b{i}"))
                    .await?;
                next.extend(MergeEntry::join(batch, clusters)?);
            }
            tracing::info!(
                "merge pass {pass}: {} entries in {} batch(es) -> {} clusters",
                entries.len(),
                batches.len(),
                next.len()
            );
            let last = batches.len() == 1 || (joining && next.len() == entries.len());
            entries = next;
            pass += 1;
            if last {
                break;
            }
        }
        tracing::info!(
            "merge: {} findings in {} clusters after {pass} pass(es)",
            findings.len(),
            entries.len()
        );
        Ok(entries.into_iter().map(|e| e.cluster).collect())
    }

    async fn cluster(
        &self,
        batch: &[MergeEntry],
        joining: bool,
        label: &str,
    ) -> Result<Vec<FindingCluster>> {
        let finding_ids: Vec<String> = batch.iter().map(|e| e.finding.id.clone()).collect();
        let shown: Vec<Finding> = batch.iter().map(|e| e.finding.clone()).collect();
        let system = MergePrompt::system(
            &self.scope,
            &self.tools.index.render_overview(),
            &self.tools.render_tool_guide(),
        );
        let user = MergePrompt::user(&shown, joining);
        for attempt in 0..=self.retries {
            let tool = SubmitClustersTool {
                finding_ids: finding_ids.clone(),
                accepted: Arc::new(AtomicBool::new(false)),
                value: Arc::new(Mutex::new(None)),
            };
            let mut tools = self.tools.tool_box();
            tools.add_tool(tool.clone());
            let request = RunRequest {
                label: format!("merge-{label}#{attempt}"),
                system_prompt: system.clone(),
                user_prompt: user.clone(),
                nudge: MergePrompt::nudge(),
                tools,
                debug_prefix: format!("{}-merge-{label}", self.debug_prefix),
                settings: self.settings.clone(),
                checkpoint: None,
                cache_system_prompt: false,
            };
            let report = self.budget.run(&self.llm, request, &tool.accepted).await?;
            let submitted = tool.value.lock().unwrap_or_else(|p| p.into_inner()).take();
            if report.end == RunEnd::Submitted
                && let Some(clusters) = submitted
            {
                tracing::info!(
                    "merge-{label}: {} entries in {} clusters after {} steps",
                    batch.len(),
                    clusters.len(),
                    report.steps
                );
                return Ok(clusters);
            }
        }
        Err(eyre!(
            "merge-{label}: no accepted clustering after {} attempt(s)",
            self.retries + 1
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evolve_knowdit_types::{EvidenceKind, FindingDraft, Severity};

    fn finding(id: &str, location: &str) -> Finding {
        Finding {
            evidence_kind: EvidenceKind::Execution,
            id: id.to_string(),
            task_key: format!("{id}-S01"),
            cells: Vec::new(),
            draft: FindingDraft {
                title: id.to_string(),
                severity: Severity::Low,
                location: location.to_string(),
                root_cause: format!("{id} cause"),
                description: String::new(),
                impact: String::new(),
                recommendation: String::new(),
            },
            verdict_rationale: String::new(),
            harness_path: None,
            evidence_tail: String::new(),
            updated_claim: None,
        }
    }

    fn cluster(representative: &str, members: &[&str]) -> FindingCluster {
        FindingCluster {
            representative: representative.to_string(),
            members: members.iter().map(|m| m.to_string()).collect(),
            root_cause: format!("{representative} shared"),
        }
    }

    #[test]
    fn batches_keep_one_function_together_and_split_only_an_oversized_one() {
        let findings = [
            finding("F-1", "Lender.redeem (src/Lender.sol:1-2)"),
            finding("F-2", "Vault.deposit (src/Vault.sol:1)"),
            finding("F-3", "Lender.redeem (src/Lender.sol:3)"),
            finding("F-4", "Lender.buy"),
            finding("F-5", "Lender.redeem"),
        ];
        let entries: Vec<MergeEntry> = findings.iter().map(MergeEntry::single).collect();
        assert_eq!(MergeEntry::batches(&entries, 5).len(), 1);
        let ids = |b: &Vec<MergeEntry>| b.iter().map(|e| e.finding.id.clone()).collect::<Vec<_>>();
        let batches = MergeEntry::batches(&entries, 3);
        let listed: Vec<Vec<String>> = batches.iter().map(ids).collect();
        assert_eq!(
            listed,
            vec![vec!["F-4"], vec!["F-1", "F-3", "F-5"], vec!["F-2"]]
        );
        let small = MergeEntry::batches(&entries, 2);
        assert!(small.iter().all(|b| b.len() <= 2));
        assert_eq!(small.iter().map(Vec::len).sum::<usize>(), 5);
    }

    #[test]
    fn a_joining_pass_expands_each_entry_into_the_findings_it_stands_for() {
        let findings = [
            finding("F-1", "Lender.redeem"),
            finding("F-2", "Lender.redeem"),
            finding("F-3", "Lender.updateBorrower"),
        ];
        let entries: Vec<MergeEntry> = findings.iter().map(MergeEntry::single).collect();
        let first = MergeEntry::join(&entries[..2], vec![cluster("F-2", &["F-1", "F-2"])]);
        let mut second_input = first.expect("first pass joins");
        second_input.extend(
            MergeEntry::join(&entries[2..], vec![cluster("F-3", &["F-3"])]).expect("single"),
        );
        assert_eq!(second_input[0].finding.draft.root_cause, "F-2 shared");
        let joined =
            MergeEntry::join(&second_input, vec![cluster("F-3", &["F-2", "F-3"])]).expect("joins");
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].cluster.representative, "F-3");
        assert_eq!(joined[0].cluster.members, vec!["F-1", "F-2", "F-3"]);
        assert!(MergeEntry::join(&second_input, vec![cluster("F-9", &["F-9"])]).is_err());
    }
}
