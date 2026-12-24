//! End-to-end self-tests for `cargo-causal` covering all 9 causal scenarios
//! against real temporary Git + Cargo repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cargo-causal"))
}

fn temp_root(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("cargo-causal-test-{}-{}-{n}", std::process::id(), label));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed:\nstdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn run_causal(repo: &Path, target: &Path, args: &[&str]) -> Output {
    Command::new(bin_path())
        .arg("causal") // exercises Cargo subcommand dispatch stripping `"causal"`
        .arg("--repo")
        .arg(repo)
        .arg("--target-dir")
        .arg(target)
        .args(args)
        .output()
        .unwrap()
}

fn setup_base_repo(root: &Path) -> (PathBuf, PathBuf, String) {
    let repo = root.join("mini");
    let target = root.join("target");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();

    fs::write(repo.join("Cargo.toml"), "[package]\nname = \"mini\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        r#"/// Check length in bounds.
///
/// ```
/// assert!(mini::is_valid_len(10));
/// ```
pub fn is_valid_len(n: usize) -> bool {
    // Bug: accepts 0!
    n <= 64
}

pub fn legacy_internal() -> u32 {
    7
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn existing_unit() {
        assert!(is_valid_len(16));
    }
}
"#,
    )
    .unwrap();
    fs::write(repo.join("tests/basic.rs"), "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n").unwrap();

    // Generate Cargo.lock cleanly.
    let st = Command::new("cargo").current_dir(&repo).env("CARGO_TARGET_DIR", &target).args(["generate-lockfile", "--quiet"]).status().unwrap();
    assert!(st.success(), "cargo generate-lockfile failed");

    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "initial base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    (repo, target, base)
}

#[test]
fn all_nine_causal_scenarios_verified() {
    let root = temp_root("all9");
    let (repo, target, base) = setup_base_repo(&root);

    // 1. Genuine RED -> GREEN fix (integration test) + JSON output check!
    git(&repo, &["checkout", "-q", "-b", "case1", &base]);
    fs::write(repo.join("src/lib.rs"), fs::read_to_string(repo.join("src/lib.rs")).unwrap().replace("n <= 64", "n > 0 && n <= 64")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn rejects_zero() {\n    assert!(!mini::is_valid_len(0));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix zero boundary"]);
    let out1 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix", "--json"]);
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(out1.status.success(), "case1 failed: {s1}\n{}", String::from_utf8_lossy(&out1.stderr));
    assert!(
        s1.contains("\"base_outcome\": \"RUNTIME_FAIL\"") && s1.contains("\"head_outcome\": \"PASSED\"") && s1.contains("\"ok\": true"),
        "case1 json: {s1}"
    );

    // 2. Vacuous test already passing on BASE -> MUST FAIL!
    git(&repo, &["checkout", "-q", "-b", "case2", &base]);
    fs::write(repo.join("src/lib.rs"), fs::read_to_string(repo.join("src/lib.rs")).unwrap().replace("n <= 64", "n > 0 && n <= 64")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn vacuous_mid() {\n    assert!(mini::is_valid_len(32));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "vacuous test"]);
    let out2 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix"]);
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(!out2.status.success() && s2.contains("ALREADY PASSED"), "case2 should reject vacuous test: {s2}");

    // 3. Compile-only failure (new public API): REJECTED under --mode fix, ACCEPTED under --mode api!
    git(&repo, &["checkout", "-q", "-b", "case3", &base]);
    let mut lib3 = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    lib3.push_str("\npub fn brand_new_api(x: usize) -> bool { x == 42 }\n");
    fs::write(repo.join("src/lib.rs"), lib3).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn test_brand_new_api() {\n    assert!(mini::brand_new_api(42));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add new api"]);
    let out3_fix = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix"]);
    assert!(!out3_fix.status.success() && String::from_utf8_lossy(&out3_fix.stdout).contains("COMPILE_ERROR"), "case3 fix should reject compile error");
    let out3_api = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "api"]);
    let s3_api = String::from_utf8_lossy(&out3_api.stdout);
    assert!(out3_api.status.success() && s3_api.contains("base=COMPILE_ERROR head=PASSED"), "case3 api should pass: {s3_api}");

    // 4. Broken fix staying RED on HEAD -> MUST FAIL!
    git(&repo, &["checkout", "-q", "-b", "case4", &base]);
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn still_broken() {\n    assert!(!mini::is_valid_len(0));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "forgot fix"]);
    let out4 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix"]);
    let s4 = String::from_utf8_lossy(&out4.stdout);
    assert!(!out4.status.success() && s4.contains("head=RUNTIME_FAIL"), "case4 must fail on HEAD: {s4}");

    // 5. #[ignore]d zero-executed witness -> MUST FAIL!
    git(&repo, &["checkout", "-q", "-b", "case5", &base]);
    fs::write(repo.join("src/lib.rs"), fs::read_to_string(repo.join("src/lib.rs")).unwrap().replace("n <= 64", "n > 0 && n <= 64")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\n#[ignore]\nfn ignored_witness() {\n    assert!(!mini::is_valid_len(0));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "ignored witness"]);
    let out5 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix"]);
    assert!(!out5.status.success(), "case5 ignored test must FAIL: {}", String::from_utf8_lossy(&out5.stdout));

    // 6. Pure refactor with `Causal-Mode: refactor` trailer (auto mode!) -> MUST PASS!
    git(&repo, &["checkout", "-q", "-b", "case6", &base]);
    fs::write(repo.join("src/lib.rs"), fs::read_to_string(repo.join("src/lib.rs")).unwrap().replace("n <= 64", "const MAX: usize = 64;\n    n <= MAX"))
        .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor max constant\n\nCausal-Mode: refactor"]);
    let out6 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD"]);
    let s6 = String::from_utf8_lossy(&out6.stdout);
    assert!(out6.status.success() && s6.contains("mode=refactor"), "case6 refactor auto-infer failed: {s6}");

    // 7. 0-test infrastructure failure on BASE (corrupt Cargo.lock with --locked) -> MUST FAIL as INFRA_ERROR!
    git(&repo, &["checkout", "-q", "-b", "case7_base", &base]);
    fs::write(repo.join("Cargo.lock"), "not valid toml === [\n").unwrap();
    git(&repo, &["add", "Cargo.lock"]);
    git(&repo, &["commit", "-q", "-m", "corrupt lockfile"]);
    let bad_base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", &base, "--", "Cargo.lock"]);
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn vacuous_under_bad_lock() {\n    assert!(mini::is_valid_len(12));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix lockfile + vacuous test"]);
    let out7 = run_causal(&repo, &target, &["--base", &bad_base, "--head", "HEAD", "--mode", "fix", "--locked"]);
    let s7 = String::from_utf8_lossy(&out7.stdout);
    assert!(!out7.status.success() && s7.contains("base=INFRA_ERROR"), "case7 must reject infra error on BASE: {s7}");

    // 8. Mixed src/lib.rs edit (production code + inline #[cfg(test)] mod unit):
    //    splits ONLY the #[cfg(test)] hunk cleanly onto BASE and proves RED -> GREEN!
    git(&repo, &["checkout", "-q", "-b", "case8", &base]);
    let lib8 = fs::read_to_string(repo.join("src/lib.rs"))
        .unwrap()
        .replace("n <= 64", "n > 0 && n <= 64")
        .replace(
            "fn existing_unit() {\n        assert!(is_valid_len(16));\n    }",
            "fn existing_unit() {\n        assert!(is_valid_len(16));\n    }\n\n    #[test]\n    fn inline_rejects_zero() {\n        assert!(!is_valid_len(0));\n    }",
        );
    fs::write(repo.join("src/lib.rs"), lib8).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix with inline unit test"]);
    let out8_cargo = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix", "--runner", "cargo"]);
    let s8_cargo = String::from_utf8_lossy(&out8_cargo.stdout);
    assert!(out8_cargo.status.success() && s8_cargo.contains("base=RUNTIME_FAIL head=PASSED"), "case8 inline #[cfg(test)] split (cargo) failed: {s8_cargo}");
    // Also verify with default runner (nextest when installed) so module-qualified `unit::inline_rejects_zero` regex works!
    let out8_auto = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix"]);
    let s8_auto = String::from_utf8_lossy(&out8_auto.stdout);
    assert!(
        out8_auto.status.success() && s8_auto.contains("base=RUNTIME_FAIL head=PASSED"),
        "case8 inline #[cfg(test)] split (auto/nextest) failed: {s8_auto}"
    );

    // 9. API retirement witnessed by a `compile_fail` doctest!
    //    On BASE `legacy_internal()` is pub so `compile_fail` FAILS (RED); on HEAD it is removed so `compile_fail` PASSES (GREEN)!
    git(&repo, &["checkout", "-q", "-b", "case9", &base]);
    let lib9 = fs::read_to_string(repo.join("src/lib.rs"))
        .unwrap()
        .replace(
            "/// ```\n/// assert!(mini::is_valid_len(10));\n/// ```",
            "/// ```\n/// assert!(mini::is_valid_len(10));\n/// ```\n///\n/// ```compile_fail\n/// let _ = mini::legacy_internal();\n/// ```",
        )
        .replace("pub fn legacy_internal() -> u32 {\n    7\n}\n", "");
    fs::write(repo.join("src/lib.rs"), lib9).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "retire legacy_internal with compile_fail witness"]);
    let out9 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix"]);
    let s9 = String::from_utf8_lossy(&out9.stdout);
    assert!(out9.status.success() && s9.contains("doctests=true") && s9.contains("base=RUNTIME_FAIL head=PASSED"), "case9 compile_fail doctest failed: {s9}");

    // 10. Multi-manifest sub-crate (`sub/Cargo.toml` standalone, NOT a workspace member!) AND helper
    //     `fn helper_before_test()` inside `#[cfg(test)] mod unit`: verifies BOTH sub-crate targeting
    //     AND that helper_before_test is NOT misattributed as a test name!
    git(&repo, &["checkout", "-q", "-b", "case10_base", &base]);
    fs::create_dir_all(repo.join("sub/src")).unwrap();
    fs::write(repo.join("sub/Cargo.toml"), "[package]\nname = \"subcrate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    fs::write(
        repo.join("sub/src/lib.rs"),
        r#"pub fn clamp_pos(x: i32) -> i32 {
    // Bug: returns negative!
    x
}

#[cfg(test)]
mod sub_tests {
    use super::*;

    fn helper_before_test(v: i32) -> i32 {
        clamp_pos(v)
    }

    #[test]
    fn positive_ok() {
        assert_eq!(helper_before_test(5), 5);
    }
}
"#,
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add standalone subcrate"]);
    let sub_base = git(&repo, &["rev-parse", "HEAD"]);
    let sub_fixed = fs::read_to_string(repo.join("sub/src/lib.rs"))
        .unwrap()
        .replace("// Bug: returns negative!\n    x", "if x < 0 { 0 } else { x }")
        .replace(
            "fn positive_ok() {\n        assert_eq!(helper_before_test(5), 5);\n    }",
            "fn positive_ok() {\n        assert_eq!(helper_before_test(5), 5);\n    }\n\n    #[test]\n    fn clamps_negative_to_zero() {\n        assert_eq!(helper_before_test(-3), 0);\n    }",
        );
    fs::write(repo.join("sub/src/lib.rs"), sub_fixed).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix negative clamp in subcrate"]);
    let out10 = run_causal(&repo, &target, &["--base", &sub_base, "--head", "HEAD", "--mode", "fix", "--json"]);
    let s10 = String::from_utf8_lossy(&out10.stdout);
    assert!(
        out10.status.success()
            && s10.contains("\"base_outcome\": \"RUNTIME_FAIL\"")
            && s10.contains("\"head_outcome\": \"PASSED\"")
            && s10.contains("clamps_negative_to_zero")
            && !s10.contains("helper_before_test"),
        "case10 multi-manifest + helper filter failed:\n{s10}\n{}",
        String::from_utf8_lossy(&out10.stderr)
    );

    // 11. `--summary-file` appends a clean Markdown summary table suitable for `$GITHUB_STEP_SUMMARY`.
    let summary_path = root.join("step-summary.md");
    let out11 = run_causal(&repo, &target, &["--base", &sub_base, "--head", "HEAD", "--mode", "fix", "--summary-file", summary_path.to_str().unwrap()]);
    assert!(out11.status.success(), "case11 summary-file run failed: {}", String::from_utf8_lossy(&out11.stderr));
    let summary_md = fs::read_to_string(&summary_path).expect("summary file should be created");
    assert!(
        summary_md.contains("### cargo-causal — PASS")
            && summary_md.contains("`RUNTIME_FAIL`")
            && summary_md.contains("`PASSED`")
            && summary_md.contains("`clamps_negative_to_zero`"),
        "case11 summary markdown unexpected:\n{summary_md}"
    );

    // 12. `--lcov-file` diff-line coverage gate: catches an uncovered added executable line
    //     in `sub/src/lib.rs` (FAIL, exit 1) and passes when every added line is hit (PASS, exit 0).
    let added_ln =
        fs::read_to_string(repo.join("sub/src/lib.rs")).unwrap().lines().position(|l| l.contains("if x < 0")).expect("changed line should exist") + 1;
    let lcov_miss = root.join("miss.info");
    fs::write(&lcov_miss, format!("SF:{}/sub/src/lib.rs\nDA:{added_ln},0\nend_of_record\n", repo.display())).unwrap();
    let out12_miss =
        run_causal(&repo, &target, &["--base", &sub_base, "--head", "HEAD", "--mode", "fix", "--lcov-file", lcov_miss.to_str().unwrap(), "--json"]);
    let s12_miss = String::from_utf8_lossy(&out12_miss.stdout);
    assert!(
        !out12_miss.status.success() && s12_miss.contains("\"coverage_covered_lines\": 0") && s12_miss.contains(&format!("sub/src/lib.rs:{added_ln}")),
        "case12 uncovered diff line should fail:\n{s12_miss}\n{}",
        String::from_utf8_lossy(&out12_miss.stderr)
    );

    let lcov_hit = root.join("hit.info");
    fs::write(&lcov_hit, format!("SF:{}/sub/src/lib.rs\nDA:{added_ln},2\nend_of_record\n", repo.display())).unwrap();
    let out12_hit = run_causal(&repo, &target, &["--base", &sub_base, "--head", "HEAD", "--mode", "fix", "--lcov-file", lcov_hit.to_str().unwrap(), "--json"]);
    let s12_hit = String::from_utf8_lossy(&out12_hit.stdout);
    assert!(
        out12_hit.status.success() && s12_hit.contains("\"coverage_covered_lines\": 1") && s12_hit.contains("\"coverage_uncovered\": []"),
        "case12 covered diff line should pass:\n{s12_hit}\n{}",
        String::from_utf8_lossy(&out12_hit.stderr)
    );

    // 13. Refactor/perf touching a #[cfg(test)] helper (without touching any #[test] fn)
    //     must pass as SkippedNoTestDiff, while fix/api must still fail closed with NoTestsMatched.
    git(&repo, &["checkout", "-q", "-b", "case13", &base]);
    let base_src = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    let with_helper = base_src.replace(
        "#[cfg(test)]\nmod unit {\n    use super::*;\n",
        "#[cfg(test)]\nmod unit {\n    use super::*;\n\n    fn sample_len() -> usize {\n        legacy_internal() as usize\n    }\n",
    );
    fs::write(repo.join("src/lib.rs"), &with_helper).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base with cfg(test) helper"]);
    let helper_base = git(&repo, &["rev-parse", "HEAD"]);

    let refactored = with_helper
        .replace("pub fn legacy_internal() -> u32 {\n    7\n}", "pub fn renamed_internal() -> u32 {\n    7\n}")
        .replace("legacy_internal() as usize", "renamed_internal() as usize");
    fs::write(repo.join("src/lib.rs"), &refactored).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor helper call\n\nCausal-Mode: refactor"]);

    for mode in ["refactor", "perf"] {
        let out_ok = run_causal(&repo, &target, &["--base", &helper_base, "--head", "HEAD", "--mode", mode, "--json"]);
        let s_ok = String::from_utf8_lossy(&out_ok.stdout);
        assert!(
            out_ok.status.success() && s_ok.contains("\"base_outcome\": \"SKIPPED_NO_TEST_DIFF\""),
            "case13 ({mode}) should pass on cfg(test) helper-only diff:\n{s_ok}\n{}",
            String::from_utf8_lossy(&out_ok.stderr)
        );
    }
    for mode in ["fix", "api"] {
        let out_fail = run_causal(&repo, &target, &["--base", &helper_base, "--head", "HEAD", "--mode", mode, "--json"]);
        let s_fail = String::from_utf8_lossy(&out_fail.stdout);
        assert!(
            !out_fail.status.success() && s_fail.contains("\"base_outcome\": \"NO_TESTS_MATCHED\""),
            "case13 ({mode}) must fail closed on cfg(test) helper-only diff:\n{s_fail}\n{}",
            String::from_utf8_lossy(&out_fail.stderr)
        );
    }

    // Case 14: Verifier/gate code changed without any test diff MUST fail closed even in refactor/perf mode (BLAKE3 #634).
    let verifier_base = git(&repo, &["rev-parse", "HEAD"]);
    fs::create_dir_all(repo.join("tools/verify")).unwrap();
    fs::write(repo.join("tools/verify/toy_isa.py"), "def check(x):\n    return x >= 0\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add toy verifier\n\nCausal-Mode: refactor"]);
    for mode in ["auto", "refactor", "perf"] {
        let out = run_causal(&repo, &target, &["--base", &verifier_base, "--head", "HEAD", "--mode", mode, "--json"]);
        let s = String::from_utf8_lossy(&out.stdout);
        assert!(
            !out.status.success() && s.contains("cannot exempt verifier/gate code"),
            "case14 ({mode}) must reject verifier change without test diff:\n{s}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Case 15: Python unittest causal check — real RED->GREEN passes, weak test ALREADY GREEN on BASE is rejected.
    let py_base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("tools/verify/toy_isa.py"), "def check(x):\n    return x > 0\n").unwrap();
    fs::write(
        repo.join("tools/verify/test_toy_isa.py"),
        "import unittest\nimport toy_isa\n\nclass T(unittest.TestCase):\n    def test_rejects_zero(self):\n        self.assertFalse(toy_isa.check(0))\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix toy verifier rejects zero"]);
    let py_ok = run_causal(&repo, &target, &["--base", &py_base, "--head", "HEAD", "--json"]);
    let s_py_ok = String::from_utf8_lossy(&py_ok.stdout);
    assert!(
        py_ok.status.success() && s_py_ok.contains("\"base_outcome\": \"RUNTIME_FAIL\"") && s_py_ok.contains("\"head_outcome\": \"PASSED\""),
        "case15a Python RED->GREEN should pass:\n{s_py_ok}\n{}",
        String::from_utf8_lossy(&py_ok.stderr)
    );

    let py_weak_base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(
        repo.join("tools/verify/test_toy_isa.py"),
        "import unittest\nimport toy_isa\n\nclass T(unittest.TestCase):\n    def test_rejects_zero(self):\n        self.assertFalse(toy_isa.check(0))\n    def test_weak_positive(self):\n        self.assertTrue(toy_isa.check(1))\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add weak python test"]);
    let py_weak = run_causal(&repo, &target, &["--base", &py_weak_base, "--head", "HEAD", "--json"]);
    let s_py_weak = String::from_utf8_lossy(&py_weak.stdout);
    assert!(
        !py_weak.status.success() && s_py_weak.contains("\"base_outcome\": \"PASSED\""),
        "case15b weak Python test already green on BASE must fail:\n{s_py_weak}\n{}",
        String::from_utf8_lossy(&py_weak.stderr)
    );

    // Case 16: Verifier change paired ONLY with a non-runnable #[cfg(test)] helper edit
    //          must STILL fail closed under refactor/perf mode (no helper-only bypass).
    let helper_bypass_base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("tools/verify/toy_isa.py"), "def check(x):\n    return x >= 1\n").unwrap();
    let lib_src = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    fs::write(repo.join("src/lib.rs"), lib_src.replace("fn sample_len() -> usize {", "fn sample_len() -> usize { // touched helper")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "verifier refactor with helper-only edit\n\nCausal-Mode: refactor"]);
    let out16 = run_causal(&repo, &target, &["--base", &helper_bypass_base, "--head", "HEAD", "--mode", "refactor", "--json"]);
    let s16 = String::from_utf8_lossy(&out16.stdout);
    assert!(
        !out16.status.success() && s16.contains("cannot exempt verifier/gate code"),
        "case16 helper-only test diff must NOT exempt verifier changes:\n{s16}\n{}",
        String::from_utf8_lossy(&out16.stderr)
    );

    // Case 17: Shell gate script change (`tools/crates-release.sh`) without a test must fail closed
    //          even under Causal-Mode: refactor, and `--version` reports version + commit.
    let sh_base = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("tools/crates-release.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "edit release script\n\nCausal-Mode: refactor"]);
    let out17 = run_causal(&repo, &target, &["--base", &sh_base, "--head", "HEAD", "--mode", "refactor", "--json"]);
    let s17 = String::from_utf8_lossy(&out17.stdout);
    assert!(
        !out17.status.success() && s17.contains("cannot exempt verifier/gate code"),
        "case17 shell gate script without test must fail closed:\n{s17}\n{}",
        String::from_utf8_lossy(&out17.stderr)
    );
    let ver = Command::new(env!("CARGO_BIN_EXE_cargo-causal")).arg("--version").output().unwrap();
    let ver_s = String::from_utf8_lossy(&ver.stdout);
    assert!(ver.status.success() && ver_s.starts_with("cargo-causal 0.2.0-dev ("), "unexpected --version: {ver_s}");

    // Case 18: Refactor commit that renames a production function and updates its test
    //          (BASE+test_diff COMPILE_ERROR, HEAD PASSED) succeeds in `refactor` mode,
    //          supports CARGO_CAUSAL_PR_BODY fallback when commit has no trailer,
    //          and lets explicit commit trailers override CARGO_CAUSAL_PR_BODY.
    let lib_pre = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    fs::write(repo.join("src/lib.rs"), format!("pub fn scale_v1(x: usize) -> usize {{ x * 2 }}\n{lib_pre}")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "seed production fn for refactor test"]);
    let ref_base = git(&repo, &["rev-parse", "HEAD"]);

    let lib_src = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    let renamed = lib_src.replace("pub fn scale_v1(x: usize) -> usize", "pub fn scale_v2(x: usize) -> usize");
    let test_append =
        "\n#[cfg(test)]\nmod refactor_rename_test {\n    #[test]\n    fn test_renamed_helper() {\n        assert_eq!(super::scale_v2(2), 4);\n    }\n}\n";
    fs::write(repo.join("src/lib.rs"), format!("{renamed}{test_append}")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "rename production fn without trailer"]);

    // Without trailer or PR body: defaults to fix and fails on COMPILE_ERROR.
    let out18_fix = run_causal(&repo, &target, &["--base", &ref_base, "--head", "HEAD", "--json"]);
    let s18_fix = String::from_utf8_lossy(&out18_fix.stdout);
    assert!(
        !out18_fix.status.success() && s18_fix.contains("\"base_outcome\": \"COMPILE_ERROR\""),
        "case18a fix mode must still reject COMPILE_ERROR:\n{s18_fix}"
    );

    // With CARGO_CAUSAL_PR_BODY="Causal-Mode: refactor": inferred as refactor and passes.
    let out18_pr = Command::new(env!("CARGO_BIN_EXE_cargo-causal"))
        .env("CARGO_CAUSAL_PR_BODY", "Summary of cleanup.\n\nCausal-Mode: refactor\n")
        .args(["--repo", repo.to_str().unwrap(), "--target-dir", target.to_str().unwrap(), "--base", &ref_base, "--head", "HEAD", "--json"])
        .output()
        .unwrap();
    let s18_pr = String::from_utf8_lossy(&out18_pr.stdout);
    assert!(
        out18_pr.status.success() && s18_pr.contains("\"mode\": \"refactor\"") && s18_pr.contains("\"base_outcome\": \"COMPILE_ERROR\""),
        "case18b PR-body refactor fallback should pass on COMPILE_ERROR:\n{s18_pr}\n{}",
        String::from_utf8_lossy(&out18_pr.stderr)
    );

    // Explicit commit trailer `Causal-Mode: bug` overrides CARGO_CAUSAL_PR_BODY="Causal-Mode: refactor".
    git(&repo, &["commit", "--amend", "-q", "-m", "rename internal helper\n\nCausal-Mode: bug"]);
    let out18_override = Command::new(env!("CARGO_BIN_EXE_cargo-causal"))
        .env("CARGO_CAUSAL_PR_BODY", "Causal-Mode: refactor")
        .args(["--repo", repo.to_str().unwrap(), "--target-dir", target.to_str().unwrap(), "--base", &ref_base, "--head", "HEAD", "--json"])
        .output()
        .unwrap();
    let s18_ov = String::from_utf8_lossy(&out18_override.stdout);
    assert!(
        !out18_override.status.success() && s18_ov.contains("\"mode\": \"fix\""),
        "case18c explicit commit trailer must override CARGO_CAUSAL_PR_BODY:\n{s18_ov}"
    );

    // Case 19: Pure `.github/workflows/*.yml` edits (exercised directly by GitHub Actions)
    //          must not require a Rust/Python unit test diff in `refactor` mode.
    let wf_base = git(&repo, &["rev-parse", "HEAD"]);
    fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    fs::write(repo.join(".github/workflows/ci.yml"), "name: CI\non: [push]\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "ci: tweak workflow matrix\n\nCausal-Mode: ci"]);
    let out19 = run_causal(&repo, &target, &["--base", &wf_base, "--head", "HEAD", "--json"]);
    let s19 = String::from_utf8_lossy(&out19.stdout);
    assert!(out19.status.success(), "case19 workflow-only YAML edit should pass cleanly:\n{s19}\n{}", String::from_utf8_lossy(&out19.stderr));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn shipped_self_test_module_is_split_as_production_plus_cfg_test_not_whole_test_file() {
    let root = temp_root("self-test-mod");
    let (repo, target, _) = setup_base_repo(&root);

    // Add an unconditional shipped runtime module named `src/self_test.rs`
    // (matching BLAKE3's `src/self_test.rs`, #14) and a `#[cfg(test)]`-gated
    // helper test module `src/extra_test.rs`.
    let lib_orig = fs::read_to_string(repo.join("src/lib.rs")).unwrap();
    fs::write(repo.join("src/lib.rs"), format!("pub mod self_test;\n#[cfg(test)]\nmod extra_test;\n\n{lib_orig}")).unwrap();
    fs::write(
        repo.join("src/self_test.rs"),
        r#"/// Runtime self-test helper (shipped production code).
pub fn init_wait_is_blocking() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_existing() {
        let _ = init_wait_is_blocking();
    }
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join("src/extra_test.rs"),
        "fn expected_len() -> usize { 10 }\n\n#[test]\nfn extra_ok() {\n    assert!(crate::is_valid_len(expected_len()));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "add shipped self_test and cfg(test) extra_test"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    // 1. Editing ONLY the shipped runtime code in `src/self_test.rs` with no test
    //    must be rejected (it is production code, not a test-only file!).
    git(&repo, &["checkout", "-q", "-b", "code-only-self-test", &base]);
    let st_src = fs::read_to_string(repo.join("src/self_test.rs")).unwrap();
    fs::write(repo.join("src/self_test.rs"), st_src.replace("false", "true")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix init_wait without adding a test"]);
    let out_no_test = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix", "--json"]);
    let s_no_test = String::from_utf8_lossy(&out_no_test.stdout);
    assert!(
        !out_no_test.status.success() && s_no_test.contains("\"ok\": false"),
        "shipped-code-only edit in src/self_test.rs must NOT pass as test-only:\n{s_no_test}\n{}",
        String::from_utf8_lossy(&out_no_test.stderr)
    );

    // 2. Fixing `src/self_test.rs` AND adding a `#[test]` inside its `#[cfg(test)]`
    //    block splits cleanly: BASE + test_patch fails RED, HEAD passes GREEN.
    git(&repo, &["checkout", "-q", "-b", "fix-self-test", &base]);
    let fixed_with_test = st_src.replace("false", "true").replace(
        "    #[test]\n    fn smoke_existing() {\n        let _ = init_wait_is_blocking();\n    }",
        "    #[test]\n    fn smoke_existing() {\n        let _ = init_wait_is_blocking();\n    }\n\n    #[test]\n    fn blocks_not_yields() {\n        assert!(init_wait_is_blocking());\n    }",
    );
    fs::write(repo.join("src/self_test.rs"), fixed_with_test).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix self_test init_wait with inline cfg(test) regression test"]);
    let out_fix = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix", "--json"]);
    let s_fix = String::from_utf8_lossy(&out_fix.stdout);
    assert!(
        out_fix.status.success() && s_fix.contains("\"base_outcome\": \"RUNTIME_FAIL\"") && s_fix.contains("\"head_outcome\": \"PASSED\""),
        "src/self_test.rs fix + inline #[cfg(test)] test must split RED -> GREEN:\n{s_fix}\n{}",
        String::from_utf8_lossy(&out_fix.stderr)
    );

    // 3. A `#[cfg(test)] mod extra_test;` file STILL counts as a whole-test file
    //    (shared helper edits + new test move together into test_patch).
    git(&repo, &["checkout", "-q", "-b", "cfg-test-mod", &base]);
    fs::write(repo.join("src/lib.rs"), fs::read_to_string(repo.join("src/lib.rs")).unwrap().replace("n <= 64", "n > 0 && n <= 64")).unwrap();
    fs::write(
        repo.join("src/extra_test.rs"),
        "fn zero_len() -> usize { 0 }\nfn expected_len() -> usize { 10 }\n\n#[test]\nfn extra_ok() {\n    assert!(crate::is_valid_len(expected_len()));\n}\n\n#[test]\nfn extra_rejects_zero() {\n    assert!(!crate::is_valid_len(zero_len()));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix zero boundary tested via #[cfg(test)] mod extra_test"]);
    let out_extra = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--mode", "fix", "--json"]);
    let s_extra = String::from_utf8_lossy(&out_extra.stdout);
    assert!(
        out_extra.status.success() && s_extra.contains("\"base_outcome\": \"RUNTIME_FAIL\"") && s_extra.contains("\"head_outcome\": \"PASSED\""),
        "#[cfg(test)] mod extra_test helper + test must still split cleanly as whole-test file:\n{s_extra}\n{}",
        String::from_utf8_lossy(&out_extra.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn multi_commit_mode_inference_handles_api_plus_fix_and_untagged_docs() {
    let root = temp_root("multi-commit-api-fix");
    let (repo, target, base) = setup_base_repo(&root);
    let lib_base = fs::read_to_string(repo.join("src/lib.rs")).unwrap();

    // Case A: Commit 1 adds a new public API (`Causal-Mode: api`), Commit 2 fixes a bug
    // in that API (`Causal-Mode: fix`). Across `base..head`, BASE + test_diff legitimately
    // hits COMPILE_ERROR because the new symbol does not exist on BASE; mode must infer `api`.
    git(&repo, &["checkout", "-q", "-b", "api-plus-fix", &base]);
    fs::write(repo.join("src/lib.rs"), format!("{lib_base}\npub fn double_len(n: usize) -> usize {{ n }}\n")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn double_len_works() {\n    assert_eq!(mini::double_len(3), 6);\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "feat: add double_len\n\nCausal-Mode: api"]);

    fs::write(repo.join("src/lib.rs"), format!("{lib_base}\npub fn double_len(n: usize) -> usize {{ n * 2 }}\n")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix: multiply by 2 in double_len\n\nCausal-Mode: fix"]);

    let out_a = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_a = String::from_utf8_lossy(&out_a.stdout);
    assert!(
        out_a.status.success() && s_a.contains("\"mode\": \"api\"") && s_a.contains("\"base_outcome\": \"COMPILE_ERROR\""),
        "api + fix multi-commit PR should infer mode=api and pass on BASE COMPILE_ERROR:\n{s_a}\n{}",
        String::from_utf8_lossy(&out_a.stderr)
    );

    // Case B: Commit 1 (`Causal-Mode: api`) + Commit 2 (untagged docs-only commit)
    // must STILL infer `api`, not escalate to `fix`!
    git(&repo, &["checkout", "-q", "-b", "api-plus-docs", &base]);
    fs::write(repo.join("src/lib.rs"), format!("{lib_base}\npub fn triple_len(n: usize) -> usize {{ n * 3 }}\n")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn triple_len_works() {\n    assert_eq!(mini::triple_len(3), 9);\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "feat: add triple_len\n\nCausal-Mode: api"]);

    fs::write(repo.join("CHANGELOG.md"), "# Changelog\n\n- Added triple_len\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "docs: update changelog"]);

    let out_b = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_b = String::from_utf8_lossy(&out_b.stdout);
    assert!(
        out_b.status.success() && s_b.contains("\"mode\": \"api\""),
        "api + untagged docs commit should remain mode=api:\n{s_b}\n{}",
        String::from_utf8_lossy(&out_b.stderr)
    );

    // Case C: Commit 1 (`Causal-Mode: refactor`) + Commit 2 (untagged docs-only commit)
    // must remain `refactor` (untagged docs commit does not escalate to `fix`).
    git(&repo, &["checkout", "-q", "-b", "refactor-plus-docs", &base]);
    fs::write(repo.join("src/lib.rs"), lib_base.replace("n <= 64", "const MAX_LEN: usize = 64;\n    n <= MAX_LEN")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor: extract MAX_LEN\n\nCausal-Mode: refactor"]);

    fs::write(repo.join("README.md"), "# mini\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "docs: add readme"]);

    let out_c = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_c = String::from_utf8_lossy(&out_c.stdout);
    assert!(
        out_c.status.success() && s_c.contains("\"mode\": \"refactor\""),
        "refactor + untagged docs commit should remain mode=refactor:\n{s_c}\n{}",
        String::from_utf8_lossy(&out_c.stderr)
    );

    // Case D: Commit 1 (`Causal-Mode: refactor`) + Commit 2 (untagged Rust code commit, no test)
    // MUST still fail closed as `fix` (`NO_TESTS_MATCHED`).
    git(&repo, &["checkout", "-q", "-b", "refactor-plus-untagged-code", &base]);
    fs::write(repo.join("src/lib.rs"), lib_base.replace("n <= 64", "const MAX_LEN: usize = 64;\n    n <= MAX_LEN")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor: extract MAX_LEN\n\nCausal-Mode: refactor"]);

    fs::write(repo.join("src/lib.rs"), lib_base.replace("n <= 64", "n > 0 && n <= 64")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix zero without trailer or test"]);

    let out_d = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_d = String::from_utf8_lossy(&out_d.stdout);
    assert!(
        !out_d.status.success() && s_d.contains("\"mode\": \"fix\"") && s_d.contains("\"base_outcome\": \"NO_TESTS_MATCHED\""),
        "refactor + untagged Rust code commit MUST fail closed as mode=fix:\n{s_d}\n{}",
        String::from_utf8_lossy(&out_d.stderr)
    );

    // Case E: Commit 1 (`Causal-Mode: fix`) + Commit 2 (`Causal-Mode: refactor`) with NO `api`
    // commit MUST still infer `fix` and reject `COMPILE_ERROR` on BASE.
    git(&repo, &["checkout", "-q", "-b", "fix-plus-refactor", &base]);
    fs::write(repo.join("src/lib.rs"), format!("{lib_base}\npub fn hidden_new() -> bool {{ true }}\n")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn calls_hidden_new() {\n    assert!(mini::hidden_new());\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix: something\n\nCausal-Mode: fix"]);

    fs::write(repo.join("README.md"), "# note\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor: note\n\nCausal-Mode: refactor"]);

    let out_e = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_e = String::from_utf8_lossy(&out_e.stdout);
    assert!(
        !out_e.status.success() && s_e.contains("\"mode\": \"fix\"") && s_e.contains("\"base_outcome\": \"COMPILE_ERROR\""),
        "fix + refactor without api MUST still infer mode=fix and reject COMPILE_ERROR:\n{s_e}\n{}",
        String::from_utf8_lossy(&out_e.stderr)
    );

    // Case F: Docs-only commit tagged `Causal-Mode: api` + code commit tagged `Causal-Mode: fix`
    // MUST NOT relax `fix` to `api` because a docs-only commit cannot introduce new code symbols.
    git(&repo, &["checkout", "-q", "-b", "docs-api-plus-fix", &base]);
    fs::write(repo.join("README.md"), "# api docs only\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "docs: mention future api\n\nCausal-Mode: api"]);

    fs::write(repo.join("src/lib.rs"), format!("{lib_base}\npub fn stealth_new() -> bool {{ true }}\n")).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn calls_stealth_new() {\n    assert!(mini::stealth_new());\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix: stealth\n\nCausal-Mode: fix"]);

    let out_f = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_f = String::from_utf8_lossy(&out_f.stdout);
    assert!(
        !out_f.status.success() && s_f.contains("\"mode\": \"fix\"") && s_f.contains("\"base_outcome\": \"COMPILE_ERROR\""),
        "docs-only Causal-Mode: api + code fix MUST still infer mode=fix and reject COMPILE_ERROR:\n{s_f}\n{}",
        String::from_utf8_lossy(&out_f.stderr)
    );

    // Case G: `Causal-Mode: refactor` + untagged test-only commit (already passing on BASE)
    // MUST still escalate to `fix` and reject the non-causal test (`PASSED` on BASE).
    git(&repo, &["checkout", "-q", "-b", "refactor-plus-untagged-test", &base]);
    fs::write(repo.join("src/lib.rs"), lib_base.replace("n <= 64", "const MAX_LEN: usize = 64;\n    n <= MAX_LEN")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor: extract MAX_LEN\n\nCausal-Mode: refactor"]);

    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn already_passes_on_base() {\n    assert!(mini::is_valid_len(64));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "test: add tautological test without trailer"]);

    let out_g = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s_g = String::from_utf8_lossy(&out_g.stdout);
    assert!(
        !out_g.status.success() && s_g.contains("\"mode\": \"fix\"") && s_g.contains("\"base_outcome\": \"PASSED\""),
        "refactor + untagged test commit MUST escalate to mode=fix and reject BASE PASSED:\n{s_g}\n{}",
        String::from_utf8_lossy(&out_g.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fix_mode_falls_back_to_integration_tests_when_unit_tests_reshape_internal_signatures_and_allows_trailer_notes() {
    let root = temp_root("integration-fallback-and-trailer");
    let repo = root.join("repo");
    let target = root.join("target");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("tests")).unwrap();

    git(&repo, &["init", "-b", "main", "-q"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "t@e"]);
    fs::write(repo.join("Cargo.toml"), "[package]\nname = \"mini\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let lib_base = "\
fn helper(n: usize) -> bool {
    n <= 64
}

pub fn is_valid_len(n: usize) -> bool {
    helper(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit_helper() {
        assert!(helper(10));
    }
}
";
    fs::write(repo.join("src/lib.rs"), lib_base).unwrap();
    fs::write(repo.join("tests/basic.rs"), "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    // Case 1: Real bug fix that reshapes private `helper(n, allow_zero)` (causing BASE + unit_test_diff
    // to fail compilation!) while adding a genuine RED->GREEN integration test in `tests/basic.rs`.
    git(&repo, &["checkout", "-q", "-b", "fix-with-unit-reshape", &base]);
    let lib_fixed = "\
fn helper(n: usize, min: usize) -> bool {
    n >= min && n <= 64
}

pub fn is_valid_len(n: usize) -> bool {
    helper(n, 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unit_helper() {
        assert!(helper(10, 1));
        assert!(!helper(0, 1));
    }
}
";
    fs::write(repo.join("src/lib.rs"), lib_fixed).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn rejects_zero_len() {\n    assert!(!mini::is_valid_len(0));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix: reject zero len and reshape private helper"]);

    let out1 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        out1.status.success()
            && s1.contains("\"mode\": \"fix\"")
            && s1.contains("\"base_outcome\": \"RUNTIME_FAIL\"")
            && s1.contains("\"head_outcome\": \"PASSED\""),
        "fix with reshaped unit helper + real RED->GREEN integration test MUST pass via integration fallback:\n{s1}\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // Case 2: Vacuous integration test + reshaped unit helper MUST STILL FAIL (`PASSED` on BASE)!
    git(&repo, &["checkout", "-q", "-b", "vacuous-int-with-unit-reshape", &base]);
    fs::write(repo.join("src/lib.rs"), lib_fixed).unwrap();
    fs::write(
        repo.join("tests/basic.rs"),
        "#[test]\nfn basic_ok() {\n    assert!(mini::is_valid_len(10));\n}\n\n#[test]\nfn vacuous_check() {\n    assert!(mini::is_valid_len(64));\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "fix: vacuous integration test"]);

    let out2 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        !out2.status.success() && s2.contains("\"base_outcome\": \"PASSED\""),
        "vacuous integration test MUST still fail closed even when unit tests fail to compile on BASE:\n{s2}\n{}",
        String::from_utf8_lossy(&out2.stderr)
    );

    // Case 3: `Causal-Mode:` trailer with trailing explanatory prose parses the leading mode token cleanly!
    git(&repo, &["checkout", "-q", "-b", "trailer-with-prose", &base]);
    fs::write(repo.join("src/lib.rs"), lib_base.replace("n <= 64", "const MAX: usize = 64;\n    n <= MAX")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "refactor: extract MAX\n\nCausal-Mode: refactor (internal constant extraction)"]);

    let out3 = run_causal(&repo, &target, &["--base", &base, "--head", "HEAD", "--json"]);
    let s3 = String::from_utf8_lossy(&out3.stdout);
    assert!(
        out3.status.success() && s3.contains("\"mode\": \"refactor\""),
        "Causal-Mode trailer with trailing prose note MUST parse leading mode token:\n{s3}\n{}",
        String::from_utf8_lossy(&out3.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}
