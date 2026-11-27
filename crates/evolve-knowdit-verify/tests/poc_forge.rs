//! Offline integration test of the PoC forge wiring against a real `forge`. Run with
//! `EVOLVE_TEST_FORGE=/path/to/forge EVOLVE_TEST_SOLC=/path/to/solc-0.8.x cargo test -p
//! evolve-knowdit-verify --test poc_forge -- --ignored`. No LLM or network access.

use std::sync::atomic::Ordering;
use std::time::Duration;

use evolve_knowdit_types::FoundryLayout;
use evolve_knowdit_verify::HarnessWorkspace;
use evolve_knowdit_verify::harness::{AttemptHandle, RunForgeTool, SourceReadBudget};
use knowdit_forge::{ForgeBackend, ForgeBackendKind, ForgeFeatures, ForgeRunner, ForgeTimeouts};
use llmy::agent::tool::ToolBox;

fn write(path: std::path::PathBuf, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

#[tokio::test]
#[ignore = "requires a local forge and solc"]
async fn an_attempt_runs_only_its_own_harness_and_releases_its_build() {
    let forge = std::env::var_os("EVOLVE_TEST_FORGE").expect("set EVOLVE_TEST_FORGE");
    let solc = std::env::var("EVOLVE_TEST_SOLC").expect("set EVOLVE_TEST_SOLC");
    let root = std::env::temp_dir().join(format!("evolve-poc-forge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    write(
        root.join("foundry.toml"),
        &format!(
            "[profile.default]\nsrc = \"src\"\ntest = \"test\"\nlibs = []\nsolc = {solc:?}\nremappings = [\"forge-std/=lib/forge-std/src/\"]\n"
        ),
    );
    write(
        root.join("lib/forge-std/src/Test.sol"),
        "pragma solidity ^0.8.0; abstract contract Test { event log_string(string message); }",
    );
    write(
        root.join("src/Vault.sol"),
        "pragma solidity ^0.8.0; contract Vault { uint256 public total; function deposit(uint256 a) external { total += a; } }",
    );
    // A project test that does not compile: the harness run must not pull it in.
    write(
        root.join("test/Broken.t.sol"),
        "pragma solidity ^0.8.0; contract Broken {",
    );
    let layout = FoundryLayout {
        root: root.canonicalize().expect("root"),
        src_dir: "src".to_string(),
        test_dir: "test".to_string(),
        via_ir: false,
        solc: None,
        remappings: Vec::new(),
        lib_dirs: Vec::new(),
    };
    let mut workspace = HarnessWorkspace::new(&layout);
    workspace.ensure().await.expect("harness root");
    let runner = ForgeRunner::new(
        ForgeBackend {
            kind: ForgeBackendKind::LocalDirect {
                binary: forge.into(),
            },
            features: ForgeFeatures::default(),
        },
        layout.root.clone(),
        ForgeTimeouts {
            test: Duration::from_secs(120),
            coverage: Duration::from_secs(120),
        },
    );
    runner
        .preflight(&workspace.root, &layout.forge_std_test_import())
        .await
        .expect("preflight");

    // A sibling reproduction that does not compile.
    write(
        workspace.root.join("Other-S01_a0/Test_Other.t.sol"),
        "pragma solidity ^0.8.0; contract Test_Other {",
    );
    let scratch = workspace
        .scratch("Vault-deposit-S01_a0", &runner)
        .await
        .expect("scratch");
    write(
        scratch.dir.join("Test_Vault.t.sol"),
        "pragma solidity ^0.8.0;\nimport \"forge-std/Test.sol\";\nimport \"src/Vault.sol\";\ncontract Test_Vault is Test {\n    Vault vault;\n    function setUp() public { vault = new Vault(); }\n    function test_violation() public {\n        vault.deposit(5);\n        bool violated = vault.total() == 5;\n        require(!violated, \"EVOLVE_VIOLATION_REACHED: total moved\");\n    }\n}\n",
    );
    let attempt = AttemptHandle::default();
    let mut tools = ToolBox::new();
    tools.add_tool(RunForgeTool {
        attempt: attempt.clone(),
        runner: scratch.runner.clone(),
        budget: SourceReadBudget::new(1, 1),
        output_tail_bytes: 4_000,
        verbosity_flag: "-vvv".to_string(),
        violation_marker: "EVOLVE_VIOLATION_REACHED:".to_string(),
    });
    let out = tools
        .invoke(
            "run_forge".to_string(),
            r#"{"match_contract": "Test_Vault"}"#.to_string(),
        )
        .await
        .expect("tool")
        .expect("runs");
    assert!(out.starts_with("[VIOLATION REACHED]"), "{out}");
    assert!(attempt.done.load(Ordering::SeqCst));
    assert!(scratch.dir.join(".forge/out").is_dir());
    assert!(
        !root.join("out").exists(),
        "the project's own artifacts stay untouched"
    );
    scratch.release().await;
    assert!(!scratch.dir.join(".forge").exists());
    std::fs::remove_dir_all(&root).expect("cleanup");
}
