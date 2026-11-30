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
    let mut cmd = Command::new("cargo");
    cmd.current_dir(work_dir).env("CARGO_TARGET_DIR", target_dir).args(["test", "--color", "never"]);
    if locked {
        cmd.arg("--locked");
    }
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
    if test_names.is_empty() && !run_doctests {
        return Ok(RunResult { outcome: Outcome::NoTestsMatched, tests_run: 0, output: String::new() });
    }

    let mut combined = String::new();
    let mut total_run = 0usize;
    let mut outcome = Outcome::Passed;

    if !test_names.is_empty() {
        match runner {
            RunnerKind::Nextest => {
                // Match both top-level `foo` and module-qualified `mod::foo` exactly (never substring-matching `foo_bar`).
                let expr = test_names.iter().map(|n| format!("test(/(^|::){n}$/)")).collect::<Vec<_>>().join(" | ");
                let mut cmd = Command::new("cargo");
                cmd.current_dir(work_dir).env("CARGO_TARGET_DIR", target_dir).args(["nextest", "run", "--color", "never", "--no-fail-fast"]);
                if locked {
                    cmd.arg("--locked");
                }
                cmd.args(["-E", &expr]);
                let (code, text, timed_out) = run_with_timeout(&mut cmd, timeout)?;
                combined.push_str(&text);
                if timed_out {
                    return Ok(RunResult { outcome: Outcome::Timeout, tests_run: total_run, output: combined });
                }
                let (step_outcome, ran) = classify_nextest_output(code, &text);
                total_run += ran;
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
                    let mut cmd = Command::new("cargo");
                    cmd.current_dir(work_dir).env("CARGO_TARGET_DIR", target_dir).args(["test", "--color", "never", "--no-fail-fast"]);
                    if locked {
                        cmd.arg("--locked");
                    }
                    cmd.args(["--", "--exact", exact_path]);
                    let (code, text, timed_out) = run_with_timeout(&mut cmd, timeout)?;
                    if !combined.is_empty() {
                        combined.push('\n');
                    }
                    combined.push_str(&text);
                    if timed_out {
                        return Ok(RunResult { outcome: Outcome::Timeout, tests_run: total_run, output: combined });
                    }
                    let (step_outcome, ran) = classify_cargo_test_output(code, &text);
                    total_run += ran;
                    match step_outcome {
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

    if run_doctests && outcome == Outcome::Passed {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(work_dir).env("CARGO_TARGET_DIR", target_dir).args(["test", "--doc", "--color", "never"]);
        if locked {
            cmd.arg("--locked");
        }
        let (code, text, timed_out) = run_with_timeout(&mut cmd, timeout)?;
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&text);
        if timed_out {
            return Ok(RunResult { outcome: Outcome::Timeout, tests_run: total_run, output: combined });
        }

        let (doc_outcome, doc_ran) = classify_cargo_test_output(code, &text);
        total_run += doc_ran;
        outcome = doc_outcome;
    }

    if total_run == 0 && outcome == Outcome::Passed {
        outcome = Outcome::NoTestsMatched;
    }

    Ok(RunResult { outcome, tests_run: total_run, output: combined })
}

fn looks_like_compile_error(text: &str) -> bool {
    text.contains("error[E") || text.contains("could not compile `") || text.contains("aborting due to ")
}

/// Strictly parse `cargo nextest` output.
/// A non-zero exit with NO parsed test-failure summary is classified as `INFRA_ERROR`,
/// NEVER `RUNTIME_FAIL` (prevents corrupt `Cargo.lock` or runner crashes from masquerading
/// as semantic RED witnesses!).
pub fn classify_nextest_output(code: Option<i32>, text: &str) -> (Outcome, usize) {
    if let Some((ran, failed)) = parse_nextest_summary(text) {
        if ran == 0 {
            return (Outcome::NoTestsMatched, 0);
        }
        if failed > 0 {
            return (Outcome::RuntimeFail, ran);
        }
        if code == Some(0) {
            return (Outcome::Passed, ran);
        }
        return (Outcome::InfraError, ran);
    }
    if code != Some(0) {
        if looks_like_compile_error(text) {
            return (Outcome::CompileError, 0);
        }
        if text.contains("0 tests run") {
            return (Outcome::NoTestsMatched, 0);
        }
        return (Outcome::InfraError, 0);
    }
    if text.contains("0 tests run") {
        return (Outcome::NoTestsMatched, 0);
    }
    (Outcome::InfraError, 0)
}

/// Strictly parse `cargo test` / `cargo test --doc` output across one or more test binaries.
pub fn classify_cargo_test_output(code: Option<i32>, text: &str) -> (Outcome, usize) {
    let mut total_passed = 0usize;
    let mut total_failed = 0usize;
    let mut saw_summary = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("test result: ") {
            // Format: `test result: ok. 3 passed; 0 failed; 0 ignored; ...`
            if let Some((_, counts)) = rest.split_once(". ") {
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
    }

    let total_run = total_passed + total_failed;
    if saw_summary {
        if total_run == 0 {
            return (Outcome::NoTestsMatched, 0);
        }
        if total_failed > 0 {
            return (Outcome::RuntimeFail, total_run);
        }
        if code == Some(0) {
            return (Outcome::Passed, total_run);
        }
        return (Outcome::InfraError, total_run);
    }

    if code != Some(0) {
        if looks_like_compile_error(text) {
            return (Outcome::CompileError, 0);
        }
        return (Outcome::InfraError, 0);
    }
    (Outcome::NoTestsMatched, 0)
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
        assert_eq!(classify_nextest_output(Some(0), "Summary [ 0.012s] 3 tests run: 3 passed, 0 skipped"), (Outcome::Passed, 3));
    }

    #[test]
    fn cargo_test_classifier_distinguishes_infra_compile_empty_and_runtime_fail() {
        assert_eq!(classify_cargo_test_output(Some(101), "error: failed to parse lock file"), (Outcome::InfraError, 0));
        assert_eq!(classify_cargo_test_output(Some(101), "error[E0425]: cannot find function `foo`"), (Outcome::CompileError, 0));
        assert_eq!(classify_cargo_test_output(Some(0), "test result: ok. 0 passed; 0 failed; 1 ignored; 0 measured"), (Outcome::NoTestsMatched, 0));
        assert_eq!(classify_cargo_test_output(Some(101), "test result: FAILED. 1 passed; 1 failed; 0 ignored"), (Outcome::RuntimeFail, 2));
        assert_eq!(classify_cargo_test_output(Some(0), "test result: ok. 2 passed; 0 failed; 0 ignored"), (Outcome::Passed, 2));
    }
}
