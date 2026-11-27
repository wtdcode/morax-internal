use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use color_eyre::eyre::{Result, WrapErr, eyre};
use evolve_knowdit_types::{ForgeRunDigest, ForgeRunKind, FoundryLayout, UpdatedClaim};
use llmy::agent::LLMYError;
use llmy::agent::tool::{ToolBox, ToolDyn, ToolEntry};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use knowdit_forge::{ForgeRunner, RunKind};

use crate::forge::{ForgeTestSummary, OutputExcerpt};

/// Where harness files live inside the project: `<test dir>/evolve_harness/<task key>/`.
#[derive(Debug, Clone)]
pub struct HarnessWorkspace {
    pub root: PathBuf,
}

impl HarnessWorkspace {
    pub fn new(layout: &FoundryLayout) -> Self {
        Self {
            root: layout.root.join(&layout.test_dir).join("evolve_harness"),
        }
    }

    /// Creates the harness root and returns its canonical path; the runner needs absolute
    /// paths for `FOUNDRY_TEST` and for computing the `--match-path` glob.
    pub async fn ensure(&mut self) -> Result<()> {
        tokio::fs::create_dir_all(&self.root)
            .await
            .wrap_err_with(|| format!("failed to create {}", self.root.display()))?;
        self.root = self.root.canonicalize()?;
        Ok(())
    }

    /// A fresh scratch directory under the harness root (`<task key>_a<attempt>` for a PoC
    /// attempt) plus the forge runner scoped to it. The runner compiles into the directory's own
    /// artifact and cache paths and skips every sibling directory, so concurrent attempts never
    /// share a build or compile each other's tests. Characters outside `[A-Za-z0-9_-]` become
    /// `_`, the alphabet forge's skip globs can match literally.
    pub async fn scratch(&self, name: &str, runner: &ForgeRunner) -> Result<TaskScratch> {
        let name = name.replace(
            |c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "_",
        );
        let dir = self.root.join(name);
        tokio::fs::create_dir_all(&dir).await?;
        let dir = dir.canonicalize().unwrap_or(dir);
        Ok(TaskScratch {
            runner: runner.clone().with_harness_dir(dir.clone())?,
            dir,
        })
    }
}

#[derive(Debug, Clone)]
pub struct TaskScratch {
    pub dir: PathBuf,
    pub runner: ForgeRunner,
}

impl TaskScratch {
    /// Drops the attempt's compiled artifacts once nothing will run forge in it again; a
    /// failure only costs disk space, so it is logged, not raised.
    pub async fn release(&self) {
        if let Err(e) = self.runner.remove_build_state().await {
            tracing::warn!("cannot remove the build state of {}: {e:#}", self.dir.display());
        }
    }
}

/// How many project inspection calls a PoC attempt may make before it must produce or run its
/// harness: `pre_draft` before the first harness file exists, then `post_forge` between two
/// forge runs. Reading is what an agent falls back to when it is unsure, and an attempt that
/// keeps reading instead of compiling spends its steps without learning what the compiler and
/// the traces would tell it. A limit of 0 leaves that phase unbounded.
#[derive(Debug, Clone, Default)]
pub struct SourceReadBudget {
    pub pre_draft: usize,
    pub post_forge: usize,
    state: Arc<Mutex<SourceReadState>>,
}

#[derive(Debug, Default)]
struct SourceReadState {
    reads: usize,
    draft_written: bool,
}

impl SourceReadBudget {
    pub fn new(pre_draft: usize, post_forge: usize) -> Self {
        Self {
            pre_draft,
            post_forge,
            state: Default::default(),
        }
    }

    /// Counts one inspection call; `Some` with the notice the agent sees, instead of the
    /// result, once the current phase's allowance is spent.
    fn reserve(&self) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (limit, notice) = if state.draft_written {
            (
                self.post_forge,
                format!(
                    "INSPECTION BUDGET REACHED ({} calls since the last forge run). Use the current harness and the forge output you have: make the smallest grounded change with `edit_harness_file` and call `run_forge` again. The budget resets after that run.",
                    self.post_forge
                ),
            )
        } else {
            (
                self.pre_draft,
                format!(
                    "INSPECTION BUDGET REACHED ({} calls before the first harness). Write a complete minimal harness now with `write_harness_file` from what you have read, then call `run_forge`; the compiler and the traces settle the rest. Reading resumes after the harness is written.",
                    self.pre_draft
                ),
            )
        };
        if limit > 0 && state.reads >= limit {
            return Some(notice);
        }
        state.reads += 1;
        None
    }

    pub fn mark_draft_written(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.draft_written = true;
        state.reads = 0;
    }

    pub fn mark_forge_result(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.draft_written {
            state.reads = 0;
        }
    }

    /// `tools` with every call routed through this budget.
    pub fn wrap(&self, tools: &ToolBox) -> Result<ToolBox> {
        let mut out = ToolBox::new();
        for (_, entry) in tools.entries() {
            out.add_dyn_tool(Box::new(BudgetedTool {
                inner: entry.clone(),
                budget: self.clone(),
            }))
            .map_err(|e| eyre!("cannot budget a project tool: {e}"))?;
        }
        Ok(out)
    }
}

/// A project inspection tool behind a [`SourceReadBudget`]: same name, description and schema,
/// so the agent sees no difference until the budget refuses a call.
#[derive(Debug, Clone)]
struct BudgetedTool {
    inner: ToolEntry,
    budget: SourceReadBudget,
}

impl ToolDyn for BudgetedTool {
    fn name(&self) -> String {
        self.inner.tool().name()
    }

    fn description(&self) -> Option<String> {
        self.inner.tool().description()
    }

    fn schema(&self) -> schemars::Schema {
        self.inner.tool().schema()
    }

    fn strict(&self) -> bool {
        self.inner.tool().strict()
    }

    fn validate(
        &self,
        arguments: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        self.inner.tool().validate(arguments)
    }

    fn run(
        &self,
        arguments: serde_json::Value,
    ) -> Pin<Box<dyn Future<Output = Result<String, LLMYError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(notice) = self.budget.reserve() {
                return Ok(notice);
            }
            self.inner.tool().run(arguments).await
        })
    }
}

/// State one PoC attempt accumulates through its tools.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct HarnessAttempt {
    pub harness_filename: Option<String>,
    pub harness_source: String,
    pub runs: Vec<ForgeRunDigest>,
    pub violation_observed: bool,
    pub concluded: Option<String>,
    pub last_summary: Option<String>,
    /// The claim `update_claim` put in place of the task's; a retry inherits it.
    #[serde(default)]
    pub updated_claim: Option<UpdatedClaim>,
}

/// The attempt state shared between the PoC tools and the run loop. `done` is raised when a
/// forge run reaches the violation marker or the agent concludes, which ends the run.
#[derive(Clone, Default)]
pub struct AttemptHandle {
    pub state: Arc<Mutex<HarnessAttempt>>,
    pub done: Arc<AtomicBool>,
    /// Raised by the first forge run; the run loop's progress checkpoint reads it.
    pub ran_forge: Arc<AtomicBool>,
    /// Whether the last forge run got past compilation and setUp into the test function.
    pub last_run_reached: Arc<AtomicBool>,
    /// Raised once a conclusion was refused because the last run never reached the sequence.
    pub unreached_refused: Arc<AtomicBool>,
}

impl std::fmt::Debug for AttemptHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AttemptHandle")
    }
}

impl AttemptHandle {
    pub fn record_harness(&self, filename: String, source: String) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        g.harness_filename = Some(filename);
        g.harness_source = source;
    }

    pub fn record_run(&self, digest: ForgeRunDigest, summary: String) {
        self.ran_forge.store(true, Ordering::SeqCst);
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if digest.violated {
            g.violation_observed = true;
            self.done.store(true, Ordering::SeqCst);
        }
        g.runs.push(digest);
        g.last_summary = Some(summary);
    }

    pub fn record_conclusion(&self, reason: String) {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        g.concluded = Some(reason);
        self.done.store(true, Ordering::SeqCst);
    }

    /// Puts `claim` in place of the task's claim unless one was already put; false then.
    pub fn record_claim_update(&self, claim: UpdatedClaim) -> bool {
        let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if g.updated_claim.is_some() {
            return false;
        }
        g.updated_claim = Some(claim);
        true
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct WriteHarnessFileArgs {
    /// The task's harness file name, as the system prompt gives it; writing again overwrites.
    pub filename: String,
    /// Full Solidity source of the test file.
    pub content: String,
}

#[derive(Debug, Clone)]
#[llmy::agent::tool(
    arguments = WriteHarnessFileArgs,
    invoke = invoke,
    name = "write_harness_file",
    description = "Write (or overwrite) this task's Foundry test file, the one file the system prompt names, inside its harness directory. Call again after every compile error or logic fix, then run_forge.",
)]
pub struct WriteHarnessFileTool {
    pub attempt: AttemptHandle,
    pub dir: PathBuf,
    /// The only file this attempt may write.
    pub filename: String,
    pub budget: SourceReadBudget,
}

impl WriteHarnessFileTool {
    async fn invoke(&self, args: WriteHarnessFileArgs) -> Result<String, LLMYError> {
        if args.filename != self.filename {
            return Ok(format!(
                "error: this task writes only `{}`; write the whole test into that file",
                self.filename
            ));
        }
        if args.content.trim().is_empty() {
            return Ok("error: content is empty".to_string());
        }
        let path = self.dir.join(&args.filename);
        if let Err(e) = tokio::fs::write(&path, &args.content).await {
            return Ok(format!("error: failed to write {}: {e}", path.display()));
        }
        let bytes = args.content.len();
        self.attempt.record_harness(args.filename, args.content);
        self.budget.mark_draft_written();
        Ok(format!("ok: wrote {bytes} bytes to {}", path.display()))
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct EditHarnessFileArgs {
    /// The task's harness file name, as the system prompt gives it.
    pub filename: String,
    /// Exact text to replace; it must occur exactly once in the current file, so include
    /// enough surrounding lines to make it unique.
    pub old_text: String,
    /// Replacement text; empty removes the span.
    pub new_text: String,
}

#[derive(Debug, Clone)]
#[llmy::agent::tool(
    arguments = EditHarnessFileArgs,
    invoke = invoke,
    name = "edit_harness_file",
    description = "Replace one exact, unique span of this task's harness file, for a local fix after a compile error or a trace (an import, a constructor argument, one call, the assertion) without rewriting the whole file. `old_text` must occur exactly once; an ambiguous or missing span is refused and the file is left unchanged. Run forge after the edit.",
)]
pub struct EditHarnessFileTool {
    pub attempt: AttemptHandle,
    pub dir: PathBuf,
    /// The only file this attempt may edit.
    pub filename: String,
}

impl EditHarnessFileTool {
    async fn invoke(&self, args: EditHarnessFileArgs) -> Result<String, LLMYError> {
        if args.filename != self.filename {
            return Ok(format!("error: this task edits only `{}`", self.filename));
        }
        if args.old_text.is_empty() {
            return Ok("error: old_text is empty".to_string());
        }
        let path = self.dir.join(&self.filename);
        let current = match tokio::fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(e) => {
                return Ok(format!(
                    "error: cannot read {}: {e}; write the file with `write_harness_file` first",
                    path.display()
                ));
            }
        };
        match current.matches(args.old_text.as_str()).count() {
            0 => {
                return Ok("error: old_text does not occur in the current file; copy it exactly from the file as last written".to_string());
            }
            1 => {}
            n => {
                return Ok(format!(
                    "error: old_text occurs {n} times; include more surrounding lines so it occurs once"
                ));
            }
        }
        let updated = current.replacen(args.old_text.as_str(), &args.new_text, 1);
        if let Err(e) = tokio::fs::write(&path, &updated).await {
            return Ok(format!("error: failed to write {}: {e}", path.display()));
        }
        self.attempt.record_harness(self.filename.clone(), updated);
        Ok(format!("ok: replaced 1 span in {}", path.display()))
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct RunForgeArgs {
    /// Test contract name to run, e.g. `Test_OF_SL_001_T01`.
    pub match_contract: String,
    /// Optional test function name filter.
    #[serde(default)]
    pub match_test: Option<String>,
}

#[derive(Debug, Clone)]
#[llmy::agent::tool(
    arguments = RunForgeArgs,
    invoke = invoke,
    name = "run_forge",
    description = "Compile and run the harness with `forge test` (traces on failure). Returns a digest (compile status, setUp status, pass/fail, whether the violation marker was reached) plus the tails of stdout and stderr. The run ends automatically once a test_ function reverts with the violation marker.",
)]
pub struct RunForgeTool {
    pub attempt: AttemptHandle,
    /// Scoped to the attempt's directory: only its test is compiled and discovered.
    pub runner: ForgeRunner,
    pub budget: SourceReadBudget,
    pub output_tail_bytes: usize,
    /// `-v` repeated, as `forge test` expects it.
    pub verbosity_flag: String,
    /// Revert-reason prefix that marks a demonstrated violation.
    pub violation_marker: String,
}

impl RunForgeTool {
    async fn invoke(&self, args: RunForgeArgs) -> Result<String, LLMYError> {
        let mut argv = vec![
            "test".to_string(),
            self.verbosity_flag.clone(),
            "--match-contract".to_string(),
            args.match_contract.clone(),
        ];
        if let Some(test) = &args.match_test {
            argv.push("--match-test".to_string());
            argv.push(test.clone());
        }
        let out = match self.runner.run(RunKind::Test, &argv).await {
            Ok(out) => out,
            Err(e) => return Ok(format!("error: forge spawn failed: {e:#}")),
        };
        let summary = ForgeTestSummary::parse(&out.stdout, &out.stderr, &self.violation_marker);
        let digest = ForgeRunDigest {
            kind: ForgeRunKind::Test,
            forge_args: argv,
            exit_code: out.exit_code,
            duration_ms: out.duration_ms,
            timed_out: out.timed_out,
            violated: summary.violated,
            stdout_tail: OutputExcerpt::tail(&out.stdout, 12_000),
            stderr_tail: OutputExcerpt::tail(&out.stderr, 6_000),
        };
        let rendered = summary.render();
        let reached = !out.timed_out
            && out.exit_code >= 0
            && !summary.compile_failed
            && !summary.setup_failed
            && summary.tests_seen > 0;
        self.attempt.last_run_reached.store(reached, Ordering::SeqCst);
        self.attempt.record_run(digest, rendered.clone());
        self.budget.mark_forge_result();
        let mut sections = Vec::new();
        if summary.violated {
            sections.push("[VIOLATION REACHED] the test_ function reverted with the violation marker; the run ends after this turn.".to_string());
        } else if out.timed_out {
            sections.push("[TIMEOUT] forge was killed at the time limit before it finished; the harness compiles or runs for too long (fuzzing, unbounded loops, a via_ir compile that pulls in many files). Narrow what the test imports and does.".to_string());
        } else if out.exit_code == -3 {
            sections.push("[OUTPUT CAP] forge printed more output than the run keeps and was killed. Shrink loop iteration counts and per-iteration console.log calls in the harness, then run again.".to_string());
        } else if out.exit_code == -2 {
            sections.push("[FORGE KILLED] forge died from a signal before finishing, most likely the memory cap on a compile or a run that allocates without bound. Reduce what the harness compiles (fewer imports) or allocates (smaller loops and arrays).".to_string());
        } else if summary.compile_failed {
            sections.push(
                "[COMPILE FAILED] fix the errors below with `edit_harness_file` (or rewrite the file when the fix is not local).".to_string(),
            );
        } else if summary.setup_failed {
            sections.push("[SETUP FAILED] setUp() reverted; the sequence never ran.".to_string());
        } else if summary.tests_seen == 0 {
            sections.push("[NO TEST RAN] forge found no matching test_ function; check the contract name, the file name suffix `.t.sol`, and that the function name starts with `test_`.".to_string());
        } else if summary.failed == 0 {
            sections.push("[TEST PASSED] the sequence ran and `violated` stayed false: the violating state was not reached this way, or `violated` reads the wrong state. Re-check the claim against the trace; if the claim is false, say so with `conclude`.".to_string());
        } else {
            sections.push("[TEST REVERTED WITHOUT THE MARKER] a step reverted before the assertion; read the trace, fix setup or the sequence.".to_string());
        }
        sections.push(format!(
            "forge exit={}{} duration_ms={}\n{}",
            out.exit_code,
            if out.timed_out { " [TIMEOUT]" } else { "" },
            out.duration_ms,
            rendered
        ));
        if !out.stderr.trim().is_empty() {
            sections.push(format!(
                "--- stderr (head) ---\n{}",
                OutputExcerpt::head(&out.stderr, self.output_tail_bytes)
            ));
        }
        sections.push(format!(
            "--- stdout (tail) ---\n{}",
            OutputExcerpt::tail(&out.stdout, self.output_tail_bytes)
        ));
        Ok(sections.join("\n"))
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ConcludeArgs {
    /// Why the claim cannot be demonstrated: the guard or state that stops every sequence you
    /// tried, with the function and line, and what the traces showed.
    pub reason: String,
}

#[derive(Debug, Clone)]
#[llmy::agent::tool(
    arguments = ConcludeArgs,
    invoke = invoke,
    name = "conclude",
    description = "End the attempt without a demonstration, when you have established from traces and source that the claimed post-state is not reachable by an unprivileged caller. State the evidence. Do not call this merely because a harness is hard to write. When the behaviour that refutes the claim itself breaks a guarantee to some party, call `update_claim` instead.",
)]
pub struct ConcludeTool {
    pub attempt: AttemptHandle,
    /// Refuse the conclusion until the attempt has run forge once.
    pub force_poc: bool,
    /// Refuse the conclusion once while the last forge run never reached the test function:
    /// such a run says nothing about the claim.
    pub refuse_unreached: bool,
}

impl ConcludeTool {
    async fn invoke(&self, args: ConcludeArgs) -> Result<String, LLMYError> {
        if args.reason.trim().len() < 40 {
            return Ok(
                "error: give a concrete reason (which check stops the sequence, where)".to_string(),
            );
        }
        if self.force_poc && !self.attempt.ran_forge.load(Ordering::SeqCst) {
            return Ok("rejected: this attempt has not run forge yet. Write the harness with `write_harness_file` and run it with `run_forge` first; conclude only from what a run shows.".to_string());
        }
        if self.refuse_unreached
            && self.attempt.ran_forge.load(Ordering::SeqCst)
            && !self.attempt.last_run_reached.load(Ordering::SeqCst)
            && !self.attempt.unreached_refused.swap(true, Ordering::SeqCst)
        {
            return Ok("rejected: your last forge run never reached the test function (it failed to compile or setUp reverted), so it shows nothing about the claim. When setUp reverts inside an inherited fixture or a project test helper (a call to a hard-coded deployed address, a fork the local EVM does not have, a helper that needs state you did not build), stop inheriting it: deploy and initialise the contracts the task needs yourself in your own setUp, run forge again and judge the claim from a run that executes the sequence. If you call `conclude` again, it is recorded.".to_string());
        }
        self.attempt.record_conclusion(args.reason);
        Ok("recorded: the attempt ends as not demonstrated".to_string())
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct UpdateClaimArgs {
    /// Why the task's claim cannot be reached: the guard or state that stops it, with the
    /// function and line, and what the runs showed.
    pub refutation: String,
    /// The claim the test pursues from now on: the party harmed, the function, and the
    /// post-state breaking a guarantee to that party that your runs showed.
    pub claim: String,
}

#[derive(Debug, Clone)]
#[llmy::agent::tool(
    arguments = UpdateClaimArgs,
    invoke = invoke,
    name = "update_claim",
    description = "Replace the task's claim, once, when your runs show the task's claim is false but the behaviour they show breaks, on its own, a guarantee the protocol owes some party: a legitimate operation that always reverts, an amount, balance or record left wrong. State why the task's claim fails, as `conclude` would, and the new claim. The attempt continues: assert the new claim's violating post-state with the marker and run forge until it fires, or `conclude` if the new claim fails too.",
)]
pub struct UpdateClaimTool {
    pub attempt: AttemptHandle,
    /// Refuse the update until the attempt has run forge once, as `conclude` is refused.
    pub force_poc: bool,
}

impl UpdateClaimTool {
    async fn invoke(&self, args: UpdateClaimArgs) -> Result<String, LLMYError> {
        if args.refutation.trim().len() < 40 || args.claim.trim().len() < 40 {
            return Ok("error: give a concrete refutation (which check stops the task's claim, where) and a concrete claim (who is harmed, through which function, what post-state)".to_string());
        }
        if self.force_poc && !self.attempt.ran_forge.load(Ordering::SeqCst) {
            return Ok("rejected: this attempt has not run forge yet. Write the harness with `write_harness_file` and run it with `run_forge` first; update the claim only from what a run shows.".to_string());
        }
        if !self.attempt.record_claim_update(UpdatedClaim {
            refutation: args.refutation,
            claim: args.claim,
        }) {
            return Ok("rejected: the claim was already updated once; pursue the updated claim until the marker fires, or `conclude`.".to_string());
        }
        Ok("recorded: the test now pursues this claim, and the demonstration is judged on it instead of the task's. Rewrite `violated` as this claim's violating post-state (the marker's message names the broken guarantee), run forge and iterate until the marker fires; `conclude` if this claim fails too.".to_string())
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ListTestFilesArgs {
    /// Optional substring filter on the relative path.
    #[serde(default)]
    pub filter: Option<String>,
}

#[derive(Debug, Clone)]
#[llmy::agent::tool(
    arguments = ListTestFilesArgs,
    invoke = invoke,
    name = "list_test_files",
    description = "List the project's existing test and script files (Foundry .t.sol, deploy scripts) so you can imitate their setUp() and deployment patterns before writing the harness.",
)]
pub struct ListTestFilesTool {
    pub repo_root: PathBuf,
    pub max_depth: usize,
}

impl ListTestFilesTool {
    async fn invoke(&self, args: ListTestFilesArgs) -> Result<String, LLMYError> {
        let mut found = Vec::new();
        for sub in [
            "test",
            "tests",
            "script",
            "scripts",
            "deploy",
            "deployments",
        ] {
            let dir = self.repo_root.join(sub);
            if dir.is_dir() {
                Self::walk(&dir, self.max_depth, &mut found);
            }
        }
        found.sort();
        let filter = args.filter.unwrap_or_default();
        let listed: Vec<String> = found
            .iter()
            .filter_map(|p| p.strip_prefix(&self.repo_root).ok())
            .map(|p| p.to_string_lossy().to_string())
            .filter(|p| filter.is_empty() || p.contains(&filter))
            .filter(|p| !p.contains("evolve_harness"))
            .take(400)
            .collect();
        if listed.is_empty() {
            return Ok("no test or script files found".to_string());
        }
        Ok(format!(
            "{} file(s)\n- {}",
            listed.len(),
            listed.join("\n- ")
        ))
    }

    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if depth > 0
                    && !matches!(
                        name.as_str(),
                        "node_modules" | "lib" | "out" | "cache" | ".git"
                    )
                {
                    Self::walk(&path, depth - 1, out);
                }
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("sol") | Some("ts") | Some("js") | Some("json")
            ) {
                out.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn force_poc_refuses_a_conclusion_before_the_first_forge_run() {
        let attempt = AttemptHandle::default();
        let tool = ConcludeTool {
            attempt: attempt.clone(),
            force_poc: true,
            refuse_unreached: false,
        };
        let reason =
            "the onlyOwner modifier on Vault.sweep (src/Vault.sol:42) stops every other caller"
                .to_string();
        let answer = tool
            .invoke(ConcludeArgs {
                reason: reason.clone(),
            })
            .await
            .expect("invoke");
        assert!(answer.starts_with("rejected"), "{answer}");
        assert!(!attempt.done.load(Ordering::SeqCst));
        attempt.ran_forge.store(true, Ordering::SeqCst);
        let answer = tool.invoke(ConcludeArgs { reason }).await.expect("invoke");
        assert!(answer.starts_with("recorded"), "{answer}");
        assert!(attempt.done.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_conclusion_after_a_run_that_never_reached_the_test_is_refused_once() {
        let attempt = AttemptHandle::default();
        let tool = ConcludeTool {
            attempt: attempt.clone(),
            force_poc: false,
            refuse_unreached: true,
        };
        let reason =
            "the onlyOwner modifier on Vault.sweep (src/Vault.sol:42) stops every other caller"
                .to_string();
        attempt.ran_forge.store(true, Ordering::SeqCst);
        let answer = tool
            .invoke(ConcludeArgs {
                reason: reason.clone(),
            })
            .await
            .expect("invoke");
        assert!(answer.starts_with("rejected"), "{answer}");
        assert!(!attempt.done.load(Ordering::SeqCst));
        let answer = tool.invoke(ConcludeArgs { reason }).await.expect("invoke");
        assert!(answer.starts_with("recorded"), "{answer}");
        assert!(attempt.done.load(Ordering::SeqCst));
    }

    #[test]
    fn the_read_budget_resets_on_the_first_draft_and_after_every_forge_run() {
        let budget = SourceReadBudget::new(2, 1);
        assert!(budget.reserve().is_none());
        assert!(budget.reserve().is_none());
        let refused = budget.reserve().expect("pre-draft budget spent");
        assert!(refused.contains("before the first harness"), "{refused}");
        budget.mark_forge_result();
        assert!(budget.reserve().is_some(), "a forge run without a draft resets nothing");
        budget.mark_draft_written();
        assert!(budget.reserve().is_none());
        let refused = budget.reserve().expect("post-forge budget spent");
        assert!(refused.contains("since the last forge run"), "{refused}");
        budget.mark_forge_result();
        assert!(budget.reserve().is_none());
        let unbounded = SourceReadBudget::new(0, 0);
        assert!((0..100).all(|_| unbounded.reserve().is_none()));
    }

    #[tokio::test]
    async fn wrapped_tools_keep_their_schema_and_answer_with_the_notice_past_the_budget() {
        let root = std::env::temp_dir().join(format!("evolve-budget-{}", std::process::id()));
        std::fs::create_dir_all(root.join("test")).expect("mkdir");
        std::fs::write(root.join("test/Base.t.sol"), "contract Base {}").expect("write");
        let mut tools = ToolBox::new();
        tools.add_tool(ListTestFilesTool {
            repo_root: root.clone(),
            max_depth: 2,
        });
        let budget = SourceReadBudget::new(1, 1);
        let wrapped = budget.wrap(&tools).expect("wrap");
        let schema = |b: &ToolBox| {
            b.entries()
                .map(|(_, e)| e.tool().schema().to_value())
                .collect::<Vec<_>>()
        };
        assert_eq!(schema(&wrapped), schema(&tools));
        let call = || wrapped.invoke("list_test_files".to_string(), "{}".to_string());
        let first = call().await.expect("tool").expect("runs");
        assert!(first.contains("test/Base.t.sol"), "{first}");
        let second = call().await.expect("tool").expect("runs");
        assert!(second.starts_with("INSPECTION BUDGET REACHED"), "{second}");
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[tokio::test]
    async fn an_edit_replaces_one_unique_span_and_updates_the_recorded_source() {
        let dir = std::env::temp_dir().join(format!("evolve-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let attempt = AttemptHandle::default();
        let budget = SourceReadBudget::new(1, 1);
        let filename = "Test_A.t.sol".to_string();
        let write = WriteHarnessFileTool {
            attempt: attempt.clone(),
            dir: dir.clone(),
            filename: filename.clone(),
            budget: budget.clone(),
        };
        let edit = EditHarnessFileTool {
            attempt: attempt.clone(),
            dir: dir.clone(),
            filename: filename.clone(),
        };
        let args = |old: &str, new: &str| EditHarnessFileArgs {
            filename: filename.clone(),
            old_text: old.to_string(),
            new_text: new.to_string(),
        };
        let missing = edit.invoke(args("a", "b")).await.expect("invoke");
        assert!(missing.contains("write_harness_file"), "{missing}");
        assert!(budget.reserve().is_none());
        write
            .invoke(WriteHarnessFileArgs {
                filename: filename.clone(),
                content: "alpha beta gamma beta".to_string(),
            })
            .await
            .expect("invoke");
        assert!(budget.reserve().is_none(), "writing the draft resets the budget");
        let ambiguous = edit.invoke(args("beta", "delta")).await.expect("invoke");
        assert!(ambiguous.contains("occurs 2 times"), "{ambiguous}");
        let other = edit
            .invoke(EditHarnessFileArgs {
                filename: "Other.t.sol".to_string(),
                ..args("alpha", "x")
            })
            .await
            .expect("invoke");
        assert!(other.contains("edits only"), "{other}");
        let ok = edit.invoke(args("alpha beta", "alpha delta")).await.expect("invoke");
        assert!(ok.starts_with("ok:"), "{ok}");
        let expected = "alpha delta gamma beta";
        assert_eq!(std::fs::read_to_string(dir.join(&filename)).expect("read"), expected);
        let state = attempt.state.lock().expect("lock").clone();
        assert_eq!(state.harness_source, expected);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[tokio::test]
    async fn the_claim_is_updated_once_after_a_forge_run_and_the_attempt_continues() {
        let attempt = AttemptHandle::default();
        let tool = UpdateClaimTool {
            attempt: attempt.clone(),
            force_poc: true,
        };
        let args = || UpdateClaimArgs {
            refutation: "Vault.withdraw (src/Vault.sol:88) burns the owner's shares only up to the caller's allowance".to_string(),
            claim: "a holder whose shares are all burned by withdraw can never call redeem again: it always reverts".to_string(),
        };
        let answer = tool.invoke(args()).await.expect("invoke");
        assert!(answer.starts_with("rejected"), "{answer}");
        attempt.ran_forge.store(true, Ordering::SeqCst);
        let answer = tool.invoke(args()).await.expect("invoke");
        assert!(answer.starts_with("recorded"), "{answer}");
        assert!(!attempt.done.load(Ordering::SeqCst));
        let answer = tool.invoke(args()).await.expect("invoke");
        assert!(answer.contains("already updated"), "{answer}");
        let state = attempt.state.lock().expect("lock").clone();
        assert!(state.updated_claim.expect("updated").claim.contains("redeem"));
    }
}
