//! Offline integration tests. Run with KNOWDIT_TEST_FORGE=/path/to/forge and
//! cached solc 0.8.36 + 0.5.16, using `cargo test -p knowdit-forge --test
//! harness_isolation -- --ignored --nocapture`. No LLM or network access.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use knowdit_forge::{
    ForgeBackend, ForgeBackendKind, ForgeFeatures, ForgeRunner, ForgeTimeouts, RunKind,
};

struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn fixture(src: &str, legacy: bool) -> (Project, ForgeRunner, PathBuf) {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("knowdit-isolation-{}-{id}", std::process::id()));
    let solc = if legacy {
        "".to_owned()
    } else {
        format!(
            "solc = {:?}\n",
            std::env::var("KNOWDIT_TEST_SOLC").expect("set KNOWDIT_TEST_SOLC to solc 0.8.36")
        )
    };
    write(
        root.join("foundry.toml"),
        &format!(
            "[profile.default]\nsrc = {src:?}\ntest = \"test\"\nlibs = []\n{solc}skip = [\"**/Excluded.sol\"]\nremappings = [\"forge-std/=lib/forge-std/src/\"]\n"
        ),
    );
    let pragma = if legacy { "=0.5.16" } else { "^0.8.0" };
    write(
        root.join("contracts_source/Unimported.sol"),
        &format!(
            "pragma solidity {pragma}; contract Unimported {{ function value() public pure returns(uint) {{ return 7; }} }}"
        ),
    );
    write(
        root.join("contracts_source/Excluded.sol"),
        "contract Test_-19 {}",
    );
    write(
        root.join("lib/forge-std/src/Test.sol"),
        "pragma solidity ^0.8.0; abstract contract Test { event log_string(string message); }",
    );
    let binary = std::env::var_os("KNOWDIT_TEST_FORGE").expect("set KNOWDIT_TEST_FORGE");
    let runner = ForgeRunner::new(
        ForgeBackend {
            kind: ForgeBackendKind::LocalDirect {
                binary: binary.into(),
            },
            features: ForgeFeatures::default(),
        },
        root.clone(),
        ForgeTimeouts {
            test: Duration::from_secs(60),
            coverage: Duration::from_secs(60),
        },
    );
    let harness = root.join("work [1]/{harness}");
    (Project(root), runner, harness)
}

fn harness(dir: &Path, contract: &str) {
    write(
        dir.join(format!("{contract}.t.sol")),
        &format!(
            r#"
pragma solidity ^0.8.0;
import {{Helper}} from "./helpers/Helper.sol";
interface VmRead {{ function getCode(string calldata path) external returns(bytes memory); }}
interface IValue {{ function value() external view returns(uint); }}
contract {contract} {{
    function test_artifact() public {{
        VmRead vm = VmRead(address(uint160(uint256(keccak256("hevm cheat code")))));
        bytes memory code = vm.getCode("contracts_source/Unimported.sol:Unimported");
        address deployed;
        assembly {{ deployed := create(0, add(code, 32), mload(code)) }}
        require(deployed != address(0));
        require(IValue(deployed).value() == Helper.value());
    }}
}}
"#
        ),
    );
    write(
        dir.join("helpers/Helper.sol"),
        "pragma solidity ^0.8.0; library Helper { function value() internal pure returns(uint) { return 7; } }",
    );
}

async fn run(runner: &ForgeRunner, kind: RunKind, contract: &str) {
    let command = if kind == RunKind::Test {
        "test"
    } else {
        "coverage"
    };
    let mut args: Vec<String> = [
        command,
        "--offline",
        "--force",
        "--match-contract",
        contract,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if kind == RunKind::Coverage {
        args.extend(["--report".into(), "lcov".into()]);
    }
    let output = runner.run(kind, &args).await.unwrap();
    assert_eq!(output.exit_code, 0, "{}\n{}", output.stdout, output.stderr);
    assert!(
        output.stdout.contains("1 tests passed"),
        "{}",
        output.stdout
    );
}

async fn check(src: &str, legacy: bool) {
    let (_project, runner, root) = fixture(src, legacy);
    let a = root.join("spec_9_72_8");
    let b = root.join("spec_-19_72_8");
    harness(&a, "GoodA");
    harness(&b, "GoodB");
    let a_runner = runner.clone().with_harness_dir(a.clone()).unwrap();
    let b_runner = runner.clone().with_harness_dir(b.clone()).unwrap();
    // New poison directories after constructing the runners must also be excluded.
    for name in [
        "spec_9_72_80",
        "spec_9_72_",
        "spec_9_72_7",
        "spec_-19_72_80",
    ] {
        write(root.join(name).join("Bad.sol"), "contract Test_-19 {}");
    }
    write(root.join("stray.sol"), "contract Test_-19 {}");
    runner.preflight(&root, "forge-std/Test.sol").await.unwrap();
    tokio::join!(
        run(&a_runner, RunKind::Test, "GoodA"),
        run(&b_runner, RunKind::Test, "GoodB")
    );
    assert!(a.join(".forge/out/Unimported.sol/Unimported.json").exists());
    assert!(b.join(".forge/out/Unimported.sol/Unimported.json").exists());
    tokio::join!(
        run(&a_runner, RunKind::Coverage, "GoodA"),
        run(&b_runner, RunKind::Coverage, "GoodB")
    );
    assert_ne!(
        a_runner.coverage_report_path(),
        b_runner.coverage_report_path()
    );
    for (scoped, own, sibling) in [
        (&a_runner, "spec_9_72_8/", "spec_-19_72_8/"),
        (&b_runner, "spec_-19_72_8/", "spec_9_72_8/"),
    ] {
        let report = std::fs::read_to_string(scoped.coverage_report_path()).unwrap();
        assert!(
            report.contains("contracts_source/Unimported.sol"),
            "{report}"
        );
        assert!(report.contains(own), "{report}");
        assert!(!report.contains(sibling), "{report}");
    }
    // A later failed compilation must not expose the previous successful report.
    write(a.join("Broken.sol"), "contract Test_-19 {}");
    let args = ["coverage", "--offline", "--report", "lcov"].map(str::to_owned);
    let failed = a_runner.run(RunKind::Coverage, &args).await.unwrap();
    assert_ne!(failed.exit_code, 0);
    assert!(!a_runner.coverage_report_path().exists());
    assert!(b_runner.coverage_report_path().exists());
}

#[tokio::test]
#[ignore = "requires offline Forge and solc"]
async fn root_sources_and_concurrent_attempts() {
    check(".", false).await;
}

#[tokio::test]
#[ignore = "requires offline Forge and solc"]
async fn arbitrary_source_directory_and_concurrent_attempts() {
    check("contracts_source", false).await;
}

#[tokio::test]
#[ignore = "requires cached solc 0.5.16 and 0.8.x"]
async fn cross_version_artifact_deployment() {
    check(".", true).await;
}
