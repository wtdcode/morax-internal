use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use evolve_knowdit_types::{FoundryLayout, OutputExcerpt, VerificationTask};

/// Bounds on the existing project tests preloaded into a harness prompt.
#[derive(Debug, Clone)]
pub struct FixtureLimits {
    /// Most relevant test files shown; 0 disables the preload.
    pub files: usize,
    /// Bytes of one test file shown (its head: imports and `setUp`).
    pub file_bytes: usize,
    /// Bytes of the whole block.
    pub context_bytes: usize,
    /// Most test files listed as failing in `setUp` on the local EVM.
    pub unusable_listed: usize,
}

/// The facts a harness-writing agent needs to produce a test that compiles inside this
/// project: the foundry config, the remappings and how existing tests import project code.
#[derive(Debug, Clone, Default)]
pub struct ProjectConventions {
    pub root: PathBuf,
    pub foundry_toml_excerpt: String,
    pub remappings: Vec<String>,
    pub sample_test_files: Vec<String>,
    pub sample_test_header: String,
    pub via_ir: bool,
    pub solc: Option<String>,
    /// The path forge-std's `Test.sol` is imported by under the project's remappings.
    pub forge_std_test: String,
    /// Every Solidity file under the test directory, generated harnesses and vendored or build
    /// trees excluded: the candidates for a preloaded fixture.
    pub test_files: Vec<PathBuf>,
    /// Test files whose `setUp` reverts on the local EVM the reproductions run on (a fork or a
    /// deployed address the project's CI provides), with the reason: never preloaded.
    pub unusable_fixtures: BTreeMap<PathBuf, String>,
}

impl ProjectConventions {
    /// `hidden` are the generated harness directories: a resumed run must not offer an earlier
    /// reproduction's test (and its synthetic mocks) as a project fixture.
    pub async fn load(layout: &FoundryLayout, foundry_excerpt: String, hidden: &[PathBuf]) -> Self {
        let root = &layout.root;
        let test_dir = root.join(&layout.test_dir);
        let hidden: Vec<PathBuf> = hidden
            .iter()
            .map(|h| h.canonicalize().unwrap_or_else(|_| h.clone()))
            .collect();
        let mut tests = Vec::new();
        Self::collect_sol(&test_dir, 6, &hidden, &mut tests);
        tests.sort();
        tests.dedup();
        let sample_test_files = tests
            .iter()
            .take(10)
            .filter_map(|p| p.strip_prefix(root).ok())
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let sample_test_header = match tests.first() {
            Some(first) => tokio::fs::read_to_string(first)
                .await
                .map(|t| Self::header_of(&t))
                .unwrap_or_default(),
            None => String::new(),
        };
        Self {
            root: root.clone(),
            foundry_toml_excerpt: foundry_excerpt,
            remappings: layout.remappings.clone(),
            sample_test_files,
            sample_test_header,
            via_ir: layout.via_ir,
            solc: layout.solc.clone(),
            forge_std_test: layout.forge_std_test_import(),
            test_files: tests,
            unusable_fixtures: BTreeMap::new(),
        }
    }

    /// The import path of forge-std's `Test.sol`, `forge-std/Test.sol` when none was resolved.
    pub fn test_import(&self) -> &str {
        if self.forge_std_test.is_empty() {
            "forge-std/Test.sol"
        } else {
            &self.forge_std_test
        }
    }

    /// Solidity files under `dir` to `depth` levels, at most 512, skipping vendored
    /// dependencies, build output and the `hidden` harness directories.
    fn collect_sol(dir: &Path, depth: usize, hidden: &[PathBuf], out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if out.len() >= 512 {
                return;
            }
            let path = entry.path();
            if path.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                let skipped = matches!(
                    name.as_str(),
                    "lib" | "node_modules" | "out" | "cache" | "artifacts" | ".git" | ".forge"
                ) || {
                    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                    hidden.iter().any(|h| canonical.starts_with(h))
                };
                if depth > 0 && !skipped {
                    Self::collect_sol(&path, depth - 1, hidden, out);
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("sol") {
                out.push(path);
            }
        }
    }

    /// Everything before the first contract / library / interface declaration: pragma and
    /// imports, which is what a new test must imitate.
    fn header_of(text: &str) -> String {
        let mut out = String::new();
        for line in text.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("contract ")
                || trimmed.starts_with("abstract contract ")
                || trimmed.starts_with("library ")
                || trimmed.starts_with("interface ")
            {
                break;
            }
            out.push_str(line);
            out.push('\n');
        }
        out.chars().take(2_000).collect()
    }

    /// The existing project tests most relevant to `task`, with their source, so the harness
    /// starts from the deployment the project's own tests use (constructor arguments,
    /// initialisation order, base fixtures) instead of guessing it. Tests that name the
    /// contracts the sequence calls rank above tests that only share common function names
    /// (`deposit`, `swap`), which otherwise let a generic base mock outrank the exact fixture.
    /// The files stay readable through the tools; this only spares the survey.
    pub async fn render_fixtures(
        &self,
        task: &VerificationTask,
        limits: &FixtureLimits,
    ) -> Option<String> {
        if limits.files == 0 {
            return None;
        }
        let tail = |name: &str| -> Option<String> {
            let tail = name
                .rsplit(['.', ':', '/', ' '])
                .find(|part| !part.is_empty())
                .unwrap_or(name);
            (tail.len() >= 3).then(|| tail.to_ascii_lowercase())
        };
        let contracts: BTreeSet<String> = task
            .sequence
            .iter()
            .map(|step| step.contract.as_str())
            .chain(task.function.iter().map(|f| f.contract.as_str()))
            .filter_map(tail)
            .collect();
        let terms: BTreeSet<String> = task
            .sequence
            .iter()
            .flat_map(|step| [step.contract.as_str(), step.function.as_str()])
            .chain(task.function.iter().map(|f| f.function.as_str()))
            .filter_map(tail)
            .chain(contracts.iter().cloned())
            .collect();
        if terms.is_empty() {
            return None;
        }
        let mut ranked = Vec::new();
        for path in self
            .test_files
            .iter()
            .filter(|p| !self.unusable_fixtures.contains_key(*p))
        {
            let Ok(source) = tokio::fs::read_to_string(path).await else {
                continue;
            };
            let lower = source.to_ascii_lowercase();
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let mut score = 0usize;
            for term in &terms {
                score += lower.matches(term.as_str()).count().min(20);
                if stem.contains(term.as_str()) {
                    score += 20;
                }
            }
            for contract in &contracts {
                score += 50 * lower.matches(contract.as_str()).count().min(20);
                if stem.contains(contract.as_str()) {
                    score += 200;
                }
            }
            if score > 0 {
                ranked.push((score, path.clone(), source));
            }
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut out = String::new();
        for (_, path, source) in ranked.into_iter().take(limits.files) {
            let relative = path.strip_prefix(&self.root).unwrap_or(&path);
            let mut entry = format!("### `{}`\n", relative.display());
            let imports = self.resolve_relative_imports(&path, &source);
            if !imports.is_empty() {
                entry.push_str(
                    "Its relative imports, as project-root paths for the harness to use:\n",
                );
                for (original, resolved) in imports {
                    entry.push_str(&format!("- `{original}` -> `{resolved}`\n"));
                }
            }
            entry.push_str(&format!(
                "```solidity\n{}\n```\n",
                OutputExcerpt::head(&source, limits.file_bytes)
            ));
            if !out.is_empty() && out.len() + entry.len() > limits.context_bytes {
                break;
            }
            out.push_str(&entry);
        }
        (!out.is_empty()).then_some(out)
    }

    /// The `./` and `../` imports of the test at `fixture`, each with the project-root path it
    /// resolves to: the harness lives in another directory, so it must import by that path.
    /// Both sides are canonicalized because projects are often copied with symlinks intact.
    fn resolve_relative_imports(&self, fixture: &Path, source: &str) -> Vec<(String, String)> {
        let Ok(import) = regex::Regex::new(r#"(?m)^\s*import(?:[^"']*)["']([^"']+)["']\s*;"#)
        else {
            return Vec::new();
        };
        let Some(parent) = fixture.parent() else {
            return Vec::new();
        };
        let root = self
            .root
            .canonicalize()
            .unwrap_or_else(|_| self.root.clone());
        let mut out: Vec<(String, String)> = import
            .captures_iter(source)
            .filter_map(|capture| capture.get(1).map(|m| m.as_str()))
            .filter(|original| original.starts_with('.'))
            .filter_map(|original| {
                let joined = parent.join(original);
                let absolute = joined.canonicalize().unwrap_or(joined);
                let relative = absolute
                    .strip_prefix(&root)
                    .or_else(|_| absolute.strip_prefix(&self.root))
                    .ok()?;
                Some((
                    original.to_string(),
                    relative.to_string_lossy().replace('\\', "/"),
                ))
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("foundry.toml (excerpt):\n```toml\n");
        out.push_str(if self.foundry_toml_excerpt.is_empty() {
            "(none)\n"
        } else {
            &self.foundry_toml_excerpt
        });
        out.push_str("\n```\nremappings:\n");
        if self.remappings.is_empty() {
            out.push_str("(none declared; forge auto-detects lib/ remappings)\n");
        } else {
            for r in &self.remappings {
                out.push_str("- ");
                out.push_str(r);
                out.push('\n');
            }
        }
        out.push_str("existing test files (imitate their imports and setUp):\n");
        if self.sample_test_files.is_empty() {
            out.push_str("(no tests found)\n");
        } else {
            for f in &self.sample_test_files {
                out.push_str("- ");
                out.push_str(f);
                out.push('\n');
            }
        }
        if !self.sample_test_header.is_empty() {
            out.push_str("header of one existing test (pragma + imports):\n```solidity\n");
            out.push_str(&self.sample_test_header);
            out.push_str("\n```\n");
        }
        if self.via_ir {
            out.push_str("the project compiles with via_ir = true; keep the harness small and expect slow compiles\n");
        }
        if let Some(solc) = &self.solc {
            out.push_str(&format!("solc pinned to {solc}; use a matching pragma\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evolve_knowdit_types::{CallStep, FunctionRef};

    fn fixture_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("evolve-fixtures-{tag}-{}", std::process::id()))
    }

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn task() -> VerificationTask {
        VerificationTask {
            id: "Vault-withdraw-S01".to_string(),
            title: String::new(),
            cells: Vec::new(),
            function: Some(FunctionRef {
                contract: "Vault".to_string(),
                function: "withdraw".to_string(),
            }),
            claim: String::new(),
            consumes: Vec::new(),
            binds: Vec::new(),
            setup: String::new(),
            sequence: vec![CallStep {
                caller: "unprivileged caller".to_string(),
                contract: "Vault".to_string(),
                function: "withdraw".to_string(),
                intention: String::new(),
            }],
            violation_condition: String::new(),
        }
    }

    #[tokio::test]
    async fn fixtures_rank_the_sequence_contract_first_and_skip_generated_harnesses() {
        let root = fixture_root("rank");
        let harness = root.join("test").join("evolve_harness");
        write(
            root.join("test/Generic.t.sol"),
            "contract Generic { function test_a() public { withdraw(); withdraw(); withdraw(); } }",
        );
        write(
            root.join("test/unit/VaultSetup.t.sol"),
            "import \"../../src/Vault.sol\";\ncontract VaultSetup { Vault vault; function setUp() public { vault = new Vault(); } }",
        );
        write(root.join("src/Vault.sol"), "contract Vault {}");
        write(
            harness.join("Vault-withdraw-S01_a0/Test_Vault.t.sol"),
            "contract Test_Vault { Vault vault; Vault again; }",
        );
        write(
            root.join("test/lib/forge-std/Vault.sol"),
            "contract Vault {}",
        );
        let layout = FoundryLayout {
            root: root.clone(),
            src_dir: "src".to_string(),
            test_dir: "test".to_string(),
            via_ir: false,
            solc: None,
            remappings: Vec::new(),
            lib_dirs: Vec::new(),
        };
        let conventions =
            ProjectConventions::load(&layout, String::new(), std::slice::from_ref(&harness)).await;
        assert_eq!(
            conventions.test_files.len(),
            2,
            "{:?}",
            conventions.test_files
        );
        let limits = FixtureLimits {
            files: 1,
            file_bytes: 8_000,
            context_bytes: 20_000,
            unusable_listed: 20,
        };
        let rendered = conventions
            .render_fixtures(&task(), &limits)
            .await
            .expect("a fixture");
        assert!(
            rendered.starts_with("### `test/unit/VaultSetup.t.sol`"),
            "{rendered}"
        );
        assert!(
            rendered.contains("`../../src/Vault.sol` -> `src/Vault.sol`"),
            "{rendered}"
        );
        assert!(!rendered.contains("Generic"), "{rendered}");
        let none = FixtureLimits { files: 0, ..limits.clone() };
        assert!(conventions.render_fixtures(&task(), &none).await.is_none());
        // A fixture whose setUp fails on the local EVM is never offered.
        let mut conventions = conventions;
        let setup = conventions
            .test_files
            .iter()
            .find(|p| p.ends_with("test/unit/VaultSetup.t.sol"))
            .cloned()
            .expect("the setup fixture");
        conventions
            .unusable_fixtures
            .insert(setup, "setup failed: call to non-contract".to_string());
        let rendered = conventions.render_fixtures(&task(), &limits).await;
        assert!(
            rendered
                .as_deref()
                .is_none_or(|r| !r.contains("VaultSetup")),
            "{rendered:?}"
        );
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[tokio::test]
    async fn the_fixture_block_stays_within_its_byte_budget() {
        let root = fixture_root("budget");
        for i in 0..6 {
            write(
                root.join(format!("test/V{i}.t.sol")),
                &format!(
                    "contract V{i} {{ Vault v; function setUp() public {{}} }}\n{}",
                    "x".repeat(30_000)
                ),
            );
        }
        let layout = FoundryLayout {
            root: root.clone(),
            src_dir: "src".to_string(),
            test_dir: "test".to_string(),
            via_ir: false,
            solc: None,
            remappings: Vec::new(),
            lib_dirs: Vec::new(),
        };
        let conventions = ProjectConventions::load(&layout, String::new(), &[]).await;
        let limits = FixtureLimits {
            files: 3,
            file_bytes: 8_000,
            context_bytes: 20_000,
            unusable_listed: 20,
        };
        let rendered = conventions
            .render_fixtures(&task(), &limits)
            .await
            .expect("a fixture");
        assert!(rendered.len() <= limits.context_bytes, "{}", rendered.len());
        assert!(rendered.contains("function setUp()"));
        assert!(rendered.contains("bytes truncated"));
        std::fs::remove_dir_all(&root).expect("cleanup");
    }
}
