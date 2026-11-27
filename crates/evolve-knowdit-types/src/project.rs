use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The Foundry layout facts every later stage needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FoundryLayout {
    /// Directory containing `foundry.toml`, absolute.
    pub root: PathBuf,
    /// `src` directory relative to `root`.
    pub src_dir: String,
    /// `test` directory relative to `root`.
    pub test_dir: String,
    pub via_ir: bool,
    pub solc: Option<String>,
    pub remappings: Vec<String>,
    pub lib_dirs: Vec<String>,
}

impl FoundryLayout {
    /// The path a test imports forge-std's `Test.sol` by: `forge-std/src/Test.sol` when the
    /// project remaps `forge-std/` to the library root rather than to its `src`, otherwise
    /// `forge-std/Test.sol`.
    pub fn forge_std_test_import(&self) -> String {
        let targets = self.remappings.iter().filter_map(|remapping| {
            let (key, target) = remapping.split_once('=')?;
            let key = key
                .rsplit(':')
                .next()
                .unwrap_or(key)
                .trim()
                .trim_end_matches('/');
            (key == "forge-std").then_some(target.trim().trim_end_matches('/'))
        });
        for target in targets {
            let dir = self.root.join(target);
            if dir.join("Test.sol").is_file() {
                break;
            }
            if dir.join("src/Test.sol").is_file() {
                return "forge-std/src/Test.sol".to_string();
            }
        }
        "forge-std/Test.sol".to_string()
    }
}

/// Engagement scope as the competition or client states it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScopeContext {
    /// In-scope source files relative to the Foundry root. Empty means every project source.
    pub in_scope: BTreeSet<String>,
    /// Explicitly out-of-scope files relative to the Foundry root.
    pub out_of_scope: BTreeSet<String>,
    /// Excerpt of the project README (architecture, roles, trust assumptions).
    pub readme_excerpt: String,
    /// Known issues or excluded classes the engagement declares.
    pub known_issues: String,
    /// The adversary and impact the audit targets, when the engagement gives its own: replaces
    /// the built-in threat model in every agent's prompt.
    #[serde(default)]
    pub threat_model: Option<String>,
}

impl ScopeContext {
    pub fn is_in_scope(&self, relative_file: &str) -> bool {
        if self.out_of_scope.contains(relative_file) {
            return false;
        }
        self.in_scope.is_empty() || self.in_scope.contains(relative_file)
    }
}

/// Persisted once per run; every stage reads the project through it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectManifest {
    /// The directory the user pointed at (dataset root).
    pub dataset_root: PathBuf,
    /// The Foundry root as originally found under `dataset_root`.
    pub source_root: PathBuf,
    /// The Foundry root the pipeline works in (a private copy when copying is enabled).
    pub layout: FoundryLayout,
    pub scope: ScopeContext,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(tag: &str, remapping: &str, test_sol: &str) -> FoundryLayout {
        let root =
            std::env::temp_dir().join(format!("forge-std-import-{tag}-{}", std::process::id()));
        let file = root.join(test_sol);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&file, "").expect("write");
        FoundryLayout {
            root,
            src_dir: "src".to_string(),
            test_dir: "test".to_string(),
            via_ir: false,
            solc: None,
            remappings: vec![remapping.to_string()],
            lib_dirs: vec!["lib".to_string()],
        }
    }

    #[test]
    fn forge_std_test_import_follows_the_remapping_target() {
        let src = layout(
            "src",
            "forge-std/=lib/forge-std/src/",
            "lib/forge-std/src/Test.sol",
        );
        assert_eq!(src.forge_std_test_import(), "forge-std/Test.sol");
        let root = layout(
            "root",
            "forge-std/=lib/forge-std/",
            "lib/forge-std/src/Test.sol",
        );
        assert_eq!(root.forge_std_test_import(), "forge-std/src/Test.sol");
        let none = layout(
            "none",
            "solady/=lib/solady/src/",
            "lib/forge-std/src/Test.sol",
        );
        assert_eq!(none.forge_std_test_import(), "forge-std/Test.sol");
        for l in [src, root, none] {
            let _ = std::fs::remove_dir_all(&l.root);
        }
    }
}
