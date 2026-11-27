use std::collections::BTreeMap;

use color_eyre::eyre::Result;
use evolve_knowdit_types::JsonStore;
use knowdit_forge::{ForgeRunner, RunKind};
use serde::{Deserialize, Serialize};

/// One test of a `forge test --json` suite.
#[derive(Debug, Deserialize)]
struct ProbeTest {
    status: String,
    #[serde(default)]
    reason: Option<String>,
}

/// One test contract of a `forge test --json` run.
#[derive(Debug, Deserialize)]
struct ProbeSuite {
    #[serde(default)]
    test_results: BTreeMap<String, ProbeTest>,
}

/// The probe's tally of one test file.
#[derive(Debug, Default)]
struct FileTally {
    passed: usize,
    failed: usize,
    /// Failure reasons by count.
    reasons: BTreeMap<String, usize>,
    setup_failure: Option<String>,
}

/// Which of the project's own test files do not run on the local EVM the reproductions run on.
/// A project whose CI forks a live network keeps tests that call contracts at fixed addresses,
/// in `setUp` or in the helpers its tests share; a reproduction that inherits such a fixture
/// reverts before its sequence does anything, so those files are kept out of the PoC prompt.
/// A file counts when a contract's `setUp` fails, or when at most `max_pass_percent` of its
/// run tests pass. Probed once per run with the project's own test command and persisted, so
/// a resumed run reuses it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FixtureProbe {
    /// Whether forge produced per-suite results. A run that did not (a compile failure, the
    /// time limit) marks nothing unusable.
    pub completed: bool,
    /// Root-relative test file → why it does not run here.
    pub broken: BTreeMap<String, String>,
}

impl FixtureProbe {
    pub async fn load_or_run(
        store: &JsonStore,
        runner: &ForgeRunner,
        max_pass_percent: usize,
    ) -> Result<Self> {
        let path = store.layout.fixture_probe_file.clone();
        if let Some(saved) = store.read_optional::<Self>(&path).await? {
            tracing::info!(
                "fixture probe exists, reusing: {} test file(s) do not run here",
                saved.broken.len()
            );
            return Ok(saved);
        }
        let argv = ["test", "--json", "--fuzz-runs", "1"].map(String::from);
        let out = runner.run(RunKind::Test, &argv).await?;
        let probe = Self::parse(&out.stdout, max_pass_percent);
        if probe.completed {
            tracing::info!(
                "fixture probe: {} test file(s) do not run on the local EVM and are not offered as fixtures",
                probe.broken.len()
            );
        } else {
            tracing::warn!(
                "fixture probe produced no test results (exit {}, timed out: {}); every project test stays a fixture candidate",
                out.exit_code,
                out.timed_out
            );
        }
        store.write(&path, &probe).await?;
        Ok(probe)
    }

    /// Reads the suites object of `forge test --json`, the last stdout line that parses as one.
    fn parse(stdout: &str, max_pass_percent: usize) -> Self {
        let Some(suites) = stdout
            .lines()
            .rev()
            .filter(|line| line.trim_start().starts_with('{'))
            .find_map(|line| serde_json::from_str::<BTreeMap<String, ProbeSuite>>(line).ok())
        else {
            return Self::default();
        };
        let mut files: BTreeMap<String, FileTally> = BTreeMap::new();
        for (suite, result) in suites {
            let Some((file, _contract)) = suite.rsplit_once(':') else {
                continue;
            };
            let entry = files.entry(file.to_string()).or_default();
            for (name, test) in result.test_results {
                let reason = test.reason.unwrap_or_default();
                match test.status.as_str() {
                    "Success" => entry.passed += 1,
                    "Failure" if name.starts_with("setUp") => {
                        entry
                            .setup_failure
                            .get_or_insert(format!("setUp fails: {reason}"));
                    }
                    "Failure" => {
                        entry.failed += 1;
                        *entry
                            .reasons
                            .entry(reason.chars().take(120).collect())
                            .or_default() += 1;
                    }
                    _ => {}
                }
            }
        }
        let broken = files
            .into_iter()
            .filter_map(|(file, tally)| {
                let FileTally {
                    passed,
                    failed,
                    reasons,
                    setup_failure,
                } = tally;
                if let Some(setup) = setup_failure {
                    return Some((file, setup));
                }
                if failed == 0 || passed * 100 > (passed + failed) * max_pass_percent {
                    return None;
                }
                let common = reasons
                    .into_iter()
                    .max_by_key(|(_, n)| *n)
                    .map(|(r, _)| r)
                    .unwrap_or_default();
                Some((
                    file,
                    format!("{failed} of {} tests fail here ({common})", passed + failed),
                ))
            })
            .collect();
        Self {
            completed: true,
            broken,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_whose_setup_or_nearly_every_test_fails_are_marked() {
        let stdout = r#"Compiling 3 files
{"test/A.t.sol:ATest":{"duration":"1ms","test_results":{"setUp()":{"status":"Failure","reason":"setup failed: call to non-contract address 0x88e6"}},"warnings":[]},"test/B.t.sol:BTest":{"duration":"1ms","test_results":{"test_ok()":{"status":"Success","reason":null},"test_bad()":{"status":"Failure","reason":"EvmError: Revert"}},"warnings":[]},"test/C.t.sol:CTest":{"duration":"1ms","test_results":{"test_a()":{"status":"Failure","reason":"EvmError: Revert"},"test_b()":{"status":"Failure","reason":"EvmError: Revert"},"test_c()":{"status":"Skipped","reason":null}},"warnings":[]}}"#;
        let probe = FixtureProbe::parse(stdout, 10);
        assert!(probe.completed);
        let files: Vec<&str> = probe.broken.keys().map(String::as_str).collect();
        assert_eq!(files, ["test/A.t.sol", "test/C.t.sol"]);
        assert!(probe.broken["test/A.t.sol"].contains("non-contract"));
        assert!(probe.broken["test/C.t.sol"].starts_with("2 of 2 tests fail"));
        assert!(!FixtureProbe::parse("Error: compilation failed", 10).completed);
    }
}
