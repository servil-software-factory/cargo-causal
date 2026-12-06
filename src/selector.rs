//! Targeted test runner supporting `cargo nextest` and `cargo test` with
//! strict outcome classification (`PASSED`, `RUNTIME_FAIL`, `COMPILE_ERROR`,
//! `NO_TESTS_MATCHED`, `INFRA_ERROR`, `TIMEOUT`).

use crate::verdict::Outcome;
use std::collections::BTreeSet;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerKind {
    Nextest,
    CargoTest,
}

impl RunnerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nextest => "nextest",
            Self::CargoTest => "cargo-test",
        }
    }

    pub fn detect(preference: &str) -> Result<Self, String> {
        match preference {
            "nextest" => Ok(Self::Nextest),
            "cargo" | "cargo-test" => Ok(Self::CargoTest),
            "auto" => {
                let ok = Command::new("cargo").args(["nextest", "--version"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
                Ok(if ok { Self::Nextest } else { Self::CargoTest })
            }
            other => Err(format!("invalid runner {other:?} (expected auto, nextest, or cargo)")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RunResult {
    pub outcome: Outcome,
    pub tests_run: usize,
    pub output: String,
}

pub(crate) fn run_with_timeout_parts(cmd: &mut Command, timeout: Duration) -> Result<(Option<i32>, String, String, bool), String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("spawn command: {e}"))?;
    let pid = child.id();

    let mut out_pipe = child.stdout.take().ok_or("missing stdout pipe")?;
    let mut err_pipe = child.stderr.take().ok_or("missing stderr pipe")?;

    let out_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = out_pipe.read_to_string(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = err_pipe.read_to_string(&mut buf);
        buf
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    // Kill entire process group on Unix so descendant rustc/test processes cannot leak or hold pipes open.
                    #[cfg(unix)]
                    let _ = Command::new("kill").args(["-9", &format!("-{pid}")]).status();
                    let _ = child.kill();
                    break child.wait().map_err(|e| format!("wait after kill: {e}"))?;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("try_wait failed: {e}")),
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok((status.code(), stdout, stderr, timed_out))
}

fn run_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<(Option<i32>, String, bool), String> {
    let (code, stdout, stderr, timed_out) = run_with_timeout_parts(cmd, timeout)?;
    let combined = if stderr.is_empty() { stdout } else { format!("{stdout}\n{stderr}") };
    Ok((code, combined, timed_out))
}

pub(crate) fn cargo_cmd(work_dir: &Path, target_dir: &Path, locked: bool, args: &[&str]) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(work_dir).env("CARGO_TARGET_DIR", target_dir).args(args);
    if locked {
        cmd.arg("--locked");
    }
    cmd
}

fn run_step(
    cmd: &mut Command,
    timeout: Duration,
    classify: fn(Option<i32>, &str) -> (Outcome, usize),
    combined: &mut String,
    total_run: &mut usize,
) -> Result<Outcome, String> {
    let (code, text, timed_out) = run_with_timeout(cmd, timeout)?;
    if !combined.is_empty() {
        combined.push('\n');
    }
    combined.push_str(&text);
    if timed_out {
        return Ok(Outcome::Timeout);
    }
    let (outcome, ran) = classify(code, &text);
    *total_run += ran;
    Ok(outcome)
}

/// Resolve exact full test paths via `cargo test -- --list` whose leaf equals
/// one of `test_names` (so `cargo test -- --exact <path>` never substring-matches
/// unrelated tests and properly handles module-qualified paths like `unit::foo`).
fn resolve_cargo_test_exact_paths(
    work_dir: &Path,
    test_names: &[String],
    target_dir: &Path,
    locked: bool,
    timeout: Duration,
) -> Result<Result<Vec<String>, (Outcome, String)>, String> {
    let mut cmd = cargo_cmd(work_dir, target_dir, locked, &["test", "--color", "never"]);
    cmd.args(["--", "--list"]);

    let (code, text, timed_out) = run_with_timeout(&mut cmd, timeout)?;
    if timed_out {
        return Ok(Err((Outcome::Timeout, text)));
    }
    if code != Some(0) {
        let out = if looks_like_compile_error(&text) { Outcome::CompileError } else { Outcome::InfraError };
        return Ok(Err((out, text)));
    }

    let wanted: BTreeSet<&str> = test_names.iter().map(String::as_str).collect();
    let mut matched = BTreeSet::new();
    for line in text.lines() {
        if let Some(path) = line.trim().strip_suffix(": test") {
            let leaf = path.rsplit("::").next().unwrap_or(path);
            if wanted.contains(leaf) {
                matched.insert(path.to_string());
            }
        }
    }
    Ok(Ok(matched.into_iter().collect()))
}

/// Run only the affected unit/integration tests and (when touched) doctests.
pub fn run_targeted(
    work_dir: &Path,
    runner: RunnerKind,
    test_names: &[String],
    run_doctests: bool,
    target_dir: &Path,
    locked: bool,
    timeout: Duration,
) -> Result<RunResult, String> {
    let mut combined = String::new();
    let mut total_run = 0usize;

    if !test_names.is_empty() {
        match runner {
            RunnerKind::Nextest => {
                // Match both top-level `foo` and module-qualified `mod::foo` exactly (never substring-matching `foo_bar`).
                let expr = test_names.iter().map(|n| format!("test(/(^|::){n}$/)")).collect::<Vec<_>>().join(" | ");
                let mut cmd = cargo_cmd(work_dir, target_dir, locked, &["nextest", "run", "--color", "never", "--no-fail-fast"]);
                cmd.args(["-E", &expr]);
                let step_outcome = run_step(&mut cmd, timeout, classify_nextest_output, &mut combined, &mut total_run)?;
                if step_outcome != Outcome::Passed {
                    return Ok(RunResult { outcome: step_outcome, tests_run: total_run, output: combined });
                }
            }
            RunnerKind::CargoTest => {
                let exact_paths = match resolve_cargo_test_exact_paths(work_dir, test_names, target_dir, locked, timeout)? {
                    Ok(paths) => paths,
                    Err((err_out, text)) => {
                        combined.push_str(&text);
                        return Ok(RunResult { outcome: err_out, tests_run: 0, output: combined });
                    }
                };
                if exact_paths.is_empty() {
                    return Ok(RunResult { outcome: Outcome::NoTestsMatched, tests_run: 0, output: combined });
                }
                let mut saw_runtime_fail = false;
                for exact_path in &exact_paths {
                    let mut cmd = cargo_cmd(work_dir, target_dir, locked, &["test", "--color", "never", "--no-fail-fast"]);
                    cmd.args(["--", "--exact", exact_path]);
                    match run_step(&mut cmd, timeout, classify_cargo_test_output, &mut combined, &mut total_run)? {
                        Outcome::Passed => {}
                        Outcome::RuntimeFail => saw_runtime_fail = true,
                        other => return Ok(RunResult { outcome: other, tests_run: total_run, output: combined }),
                    }
                }
                if saw_runtime_fail {
                    return Ok(RunResult { outcome: Outcome::RuntimeFail, tests_run: total_run, output: combined });
                }
            }
        }
    }

    if run_doctests {
        let mut cmd = cargo_cmd(work_dir, target_dir, locked, &["test", "--doc", "--color", "never"]);
        let doc_outcome = run_step(&mut cmd, timeout, classify_cargo_test_output, &mut combined, &mut total_run)?;
        if doc_outcome != Outcome::Passed {
            return Ok(RunResult { outcome: doc_outcome, tests_run: total_run, output: combined });
        }
    }

    let outcome = if total_run == 0 { Outcome::NoTestsMatched } else { Outcome::Passed };
    Ok(RunResult { outcome, tests_run: total_run, output: combined })
}

fn looks_like_compile_error(text: &str) -> bool {
    text.contains("error[E") || text.contains("could not compile `") || text.contains("aborting due to ")
}

/// Shared fail-closed summary-to-outcome classifier across `cargo nextest` and `cargo test`.
fn classify_summary(code: Option<i32>, text: &str, summary: Option<(usize, usize)>, no_tests_hint: bool, silent_zero_is_no_tests: bool) -> (Outcome, usize) {
    if let Some((ran, failed)) = summary {
        if ran == 0 {
            return (Outcome::NoTestsMatched, 0);
        }
        if failed > 0 {
            return (Outcome::RuntimeFail, ran);
        }
        return if code == Some(0) { (Outcome::Passed, ran) } else { (Outcome::InfraError, ran) };
    }
    if code != Some(0) {
        if looks_like_compile_error(text) {
            return (Outcome::CompileError, 0);
        }
        if no_tests_hint {
            return (Outcome::NoTestsMatched, 0);
        }
        return (Outcome::InfraError, 0);
    }
    if no_tests_hint || silent_zero_is_no_tests {
        return (Outcome::NoTestsMatched, 0);
    }
    (Outcome::InfraError, 0)
}

/// Strictly parse `cargo nextest` output.
/// A non-zero exit with NO parsed test-failure summary is classified as `INFRA_ERROR`,
/// NEVER `RUNTIME_FAIL` (prevents corrupt `Cargo.lock` or runner crashes from masquerading
/// as semantic RED witnesses!).
pub fn classify_nextest_output(code: Option<i32>, text: &str) -> (Outcome, usize) {
    classify_summary(code, text, parse_nextest_summary(text), text.contains("0 tests run"), false)
}

/// Strictly parse `cargo test` / `cargo test --doc` output across one or more test binaries.
pub fn classify_cargo_test_output(code: Option<i32>, text: &str) -> (Outcome, usize) {
    let mut total_passed = 0usize;
    let mut total_failed = 0usize;
    let mut saw_summary = false;

    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("test result: ")
            && let Some((_, counts)) = rest.split_once(". ")
        {
            let mut passed = None;
            let mut failed = None;
            for part in counts.split(';') {
                let p = part.trim();
                if let Some(n) = p.strip_suffix(" passed") {
                    passed = n.trim().parse::<usize>().ok();
                } else if let Some(n) = p.strip_suffix(" failed") {
                    failed = n.trim().parse::<usize>().ok();
                }
            }
            if let (Some(p), Some(f)) = (passed, failed) {
                saw_summary = true;
                total_passed += p;
                total_failed += f;
            }
        }
    }

    classify_summary(code, text, saw_summary.then_some((total_passed + total_failed, total_failed)), false, true)
}

fn parse_nextest_summary(text: &str) -> Option<(usize, usize)> {
    // Format: `Summary [   0.042s] 3 tests run: 2 passed, 1 failed, 0 skipped`
    let mut last: Option<(usize, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(idx) = trimmed.find("Summary [") {
            let after_bracket = trimmed[idx..].split_once("] ")?.1;
            let (run_part, rest) = after_bracket.split_once(':')?;
            let ran: usize = run_part.split_whitespace().next()?.parse().ok()?;
            let mut failed = 0usize;
            for item in rest.split(',') {
                let it = item.trim();
                if let Some(n) = it.strip_suffix(" failed") {
                    failed = n.trim().parse().ok()?;
                }
            }
            last = Some((ran, failed));
        }
    }
    last
}

/// Run targeted Python `unittest` files (`tools/**/test_*.py`, `*_test.py`) with
/// strict outcome classification (`PASSED`, `RUNTIME_FAIL`, `COMPILE_ERROR`,
/// `NO_TESTS_MATCHED`, `INFRA_ERROR`, `TIMEOUT`).
pub fn run_python_tests(wt_root: &Path, py_tests: &[String], timeout: Duration) -> Result<RunResult, String> {
    let mut total_run = 0usize;
    let mut combined = String::new();
    let mut saw_runtime_fail = false;
    let mut saw_compile_error = false;

    for rel in py_tests {
        let abs = wt_root.join(rel);
        if !abs.exists() {
            saw_compile_error = true;
            continue;
        }
        let parent = abs.parent().unwrap_or(wt_root);
        let mut cmd = Command::new("python3");
        cmd.current_dir(wt_root).env("PYTHONPATH", parent).args(["-m", "unittest", rel]);
        let (code, stdout, stderr, timed_out) = run_with_timeout_parts(&mut cmd, timeout)?;
        let out = format!("{stdout}{stderr}");
        if !out.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&out);
        }
        if timed_out {
            return Ok(RunResult { outcome: Outcome::Timeout, tests_run: total_run, output: combined });
        }
        let (outcome, ran) = classify_python_unittest_output(code, &out);
        total_run += ran;
        match outcome {
            Outcome::Passed => {}
            Outcome::RuntimeFail => saw_runtime_fail = true,
            Outcome::CompileError => saw_compile_error = true,
            Outcome::NoTestsMatched => {}
            other => return Ok(RunResult { outcome: other, tests_run: total_run, output: combined }),
        }
    }

    let outcome = if saw_runtime_fail {
        Outcome::RuntimeFail
    } else if saw_compile_error {
        Outcome::CompileError
    } else if total_run > 0 {
        Outcome::Passed
    } else {
        Outcome::NoTestsMatched
    };
    Ok(RunResult { outcome, tests_run: total_run, output: combined })
}

fn parse_python_ran(text: &str) -> Option<usize> {
    let mut last = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Ran ")
            && let Some(n_str) = rest.split_whitespace().next()
            && rest.contains(" test")
            && let Ok(n) = n_str.parse::<usize>()
        {
            last = Some(n);
        }
    }
    last
}

fn classify_python_unittest_output(code: Option<i32>, text: &str) -> (Outcome, usize) {
    let ran = parse_python_ran(text);
    let is_loader_error = text.contains("unittest.loader._FailedTest");
    match (code, ran) {
        (Some(0), Some(0)) => (Outcome::NoTestsMatched, 0),
        (Some(0), Some(n)) => (Outcome::Passed, n),
        (Some(0), None) => (Outcome::NoTestsMatched, 0),
        (_, Some(n)) if n > 0 && is_loader_error => (Outcome::CompileError, n),
        (_, Some(n)) if n > 0 => (Outcome::RuntimeFail, n),
        _ if text.contains("SyntaxError:") || text.contains("ImportError:") || text.contains("ModuleNotFoundError:") || text.contains("AttributeError:") => {
            (Outcome::CompileError, 0)
        }
        _ => (Outcome::InfraError, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nextest_classifier_distinguishes_infra_compile_empty_and_runtime_fail() {
        // 0-test non-zero exit (e.g. corrupt Cargo.lock under --locked) MUST be InfraError, never RuntimeFail!
        assert_eq!(classify_nextest_output(Some(101), "error: failed to parse lock file"), (Outcome::InfraError, 0));
        assert_eq!(classify_nextest_output(Some(101), "error[E0425]: cannot find function `foo`"), (Outcome::CompileError, 0));
        assert_eq!(classify_nextest_output(Some(0), "Summary [ 0.001s] 0 tests run: 0 passed, 0 skipped"), (Outcome::NoTestsMatched, 0));
        assert_eq!(classify_nextest_output(Some(100), "Summary [ 0.012s] 2 tests run: 1 passed, 1 failed"), (Outcome::RuntimeFail, 2));
        assert_eq!(classify_nextest_output(Some(101), "Summary [ 0.012s] 3 tests run: 3 passed, 0 skipped"), (Outcome::InfraError, 3));
        assert_eq!(classify_nextest_output(Some(0), "Summary [ 0.012s] 3 tests run: 3 passed, 0 skipped"), (Outcome::Passed, 3));
    }

    #[test]
    fn cargo_test_classifier_distinguishes_infra_compile_empty_and_runtime_fail() {
        assert_eq!(classify_cargo_test_output(Some(101), "error: failed to parse lock file"), (Outcome::InfraError, 0));
        assert_eq!(classify_cargo_test_output(Some(101), "error[E0425]: cannot find function `foo`"), (Outcome::CompileError, 0));
        assert_eq!(classify_cargo_test_output(Some(0), "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured"), (Outcome::NoTestsMatched, 0));
        assert_eq!(classify_cargo_test_output(Some(101), "test result: FAILED. 1 passed; 1 failed; 0 ignored"), (Outcome::RuntimeFail, 2));
        assert_eq!(classify_cargo_test_output(Some(101), "test result: ok. 2 passed; 0 failed; 0 ignored"), (Outcome::InfraError, 2));
        assert_eq!(classify_cargo_test_output(Some(0), "test result: ok. 2 passed; 0 failed; 0 ignored"), (Outcome::Passed, 2));
    }

    #[test]
    fn python_unittest_classifier_distinguishes_pass_fail_loader_empty_and_infra() {
        assert_eq!(classify_python_unittest_output(Some(0), "Ran 4 tests in 0.01s\n\nOK\n"), (Outcome::Passed, 4));
        assert_eq!(classify_python_unittest_output(Some(0), "Ran 0 tests in 0.00s\n\nOK\n"), (Outcome::NoTestsMatched, 0));
        assert_eq!(classify_python_unittest_output(Some(1), "FAIL: test_a\nRan 2 tests in 0.01s\n\nFAILED (failures=1)\n"), (Outcome::RuntimeFail, 2));
        assert_eq!(
            classify_python_unittest_output(Some(1), "ERROR: foo (unittest.loader._FailedTest)\nImportError: no module\nRan 1 test in 0.00s\n"),
            (Outcome::CompileError, 1)
        );
        assert_eq!(classify_python_unittest_output(Some(2), "python3: unrecognized argument\n"), (Outcome::InfraError, 0));
    }
}
