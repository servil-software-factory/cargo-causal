//! `cargo-causal`: Deterministic RED->GREEN Causal Testing for Rust/Cargo repositories.
//!
//! Implements Servil Software Factory Manual Chapter 2 (*Causal Testing*) with
//! zero third-party runtime dependencies:
//! 1. Splits `base..head` into `test_diff` (test files, inline `#[cfg(test)]`
//!    hunks, and doc-comment code fences) vs `code_diff`.
//! 2. Checks out an isolated detached worktree at `base` and applies ONLY `test_diff`.
//! 3. Runs ONLY the added/modified tests (and touched doctests) on `base + test_diff`,
//!    strictly distinguishing `RUNTIME_FAIL`, `COMPILE_ERROR`, `NO_TESTS_MATCHED`,
//!    `INFRA_ERROR`, and `TIMEOUT`.
//! 4. Runs the exact same targeted tests on `head` and verifies GREEN.

pub mod coverage;
pub mod git_split;
pub mod selector;
pub mod verdict;
pub mod worktree;

use crate::coverage::{collect_lcov, evaluate_diff_coverage};
use crate::git_split::{ManifestTarget, split_diff};
use crate::selector::{RunResult, RunnerKind, run_python_tests, run_targeted};
use crate::verdict::{Mode, Outcome, Verdict};
use crate::worktree::ScratchWorktrees;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Configuration for running a causal check on `base..head`.
#[derive(Clone, Debug)]
pub struct CheckConfig {
    pub repo: PathBuf,
    pub base: String,
    pub head: String,
    /// `None` auto-infers from `Causal-Mode:` git trailers across `base..head` (strictest wins).
    pub mode: Option<Mode>,
    pub runner: RunnerKind,
    pub target_dir: PathBuf,
    pub locked: bool,
    pub timeout: Duration,
    /// If true, run `cargo llvm-cov --lcov` on HEAD and verify every added/modified executable code line ran.
    pub coverage: bool,
    /// Optional pre-generated LCOV report path to evaluate diff coverage against (skips invoking `cargo llvm-cov`).
    pub lcov_file: Option<PathBuf>,
}

/// Infer commit mode from `Causal-Mode: <mode>` git trailers across non-merge
/// commits in `base..head`.
///
/// - `fix` and `api` both strictly require a causal witness (rejecting tests
///   that already pass on `BASE`), so a trailing `refactor`/`perf` commit can
///   never weaken an earlier `fix`/`api` commit.
/// - Because any `Causal-Mode: api` commit introduces new symbols absent from
///   `BASE`, combining `api` with `fix` (or untagged commits) in one PR yields
///   `Mode::Api` rather than falsely failing on expected `BASE` compile errors.
/// - Untagged commits that touch only non-code files (e.g. docs, changelogs,
///   manifests) do not escalate the inferred mode to `Mode::Fix`; untagged
///   commits touching tracked code or test files still fail closed to `Mode::Fix`.
pub fn infer_mode(repo: &Path, base: &str, head: &str) -> Result<Mode, String> {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["log", "--no-merges", "--format=%H%x00%B%x00", &format!("{base}..{head}")])
        .output()
        .map_err(|e| format!("spawn git log: {e}"))?;
    if !out.status.success() {
        return Err(format!("git log {base}..{head} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let mut parts = raw.split('\0');
    let mut commits: Vec<(&str, &str)> = Vec::new();
    while let Some(sha_raw) = parts.next() {
        let sha = sha_raw.trim();
        if sha.is_empty() {
            continue;
        }
        let Some(msg) = parts.next() else {
            break;
        };
        commits.push((sha, msg));
    }
    if !commits.is_empty() {
        let mut any_explicit = false;
        let mut saw_api = false;
        let mut strictest = Mode::Refactor;
        for (sha, msg) in &commits {
            match extract_causal_trailer(msg) {
                Some(m) => {
                    any_explicit = true;
                    if m == Mode::Api && commit_touches_code_or_test(repo, sha)? {
                        saw_api = true;
                    }
                    strictest = strictest.max(m);
                }
                None => {
                    if commit_touches_code_or_test(repo, sha)? {
                        strictest = strictest.max(Mode::Fix);
                    }
                }
            }
        }
        if any_explicit {
            return Ok(if saw_api { Mode::Api } else { strictest });
        }
        if let Some(m) = std::env::var("CARGO_CAUSAL_PR_BODY").ok().as_deref().and_then(extract_causal_trailer) {
            return Ok(m);
        }
        return Ok(Mode::Fix);
    }
    let single = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["log", "-1", "--format=%B", head])
        .output()
        .map_err(|e| format!("spawn git log -1: {e}"))?;
    let msg = String::from_utf8_lossy(&single.stdout);
    if let Some(m) = extract_causal_trailer(&msg) {
        return Ok(m);
    }
    if let Some(m) = std::env::var("CARGO_CAUSAL_PR_BODY").ok().as_deref().and_then(extract_causal_trailer) {
        return Ok(m);
    }
    Ok(Mode::Fix)
}

fn commit_touches_code_or_test(repo: &Path, sha: &str) -> Result<bool, String> {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["diff-tree", "--no-commit-id", "--name-only", "-r", "-z", "--root", sha])
        .output()
        .map_err(|e| format!("spawn git diff-tree {sha}: {e}"))?;
    if !out.status.success() {
        return Err(format!("git diff-tree {sha} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    Ok(raw.split('\0').filter(|p| !p.is_empty()).any(git_split::is_tracked_code_or_test_path))
}

fn extract_causal_trailer(commit_msg: &str) -> Option<Mode> {
    commit_msg.lines().find_map(|line| {
        let (k, v) = line.trim().split_once(':')?;
        if !k.trim().eq_ignore_ascii_case("causal-mode") {
            return None;
        }
        let tok = v.split_whitespace().next()?.trim_end_matches([',', ';', '.']);
        Mode::parse(tok).ok()
    })
}

fn tail_snippet(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars { s.to_string() } else { chars[chars.len() - max_chars..].iter().collect() }
}

/// Priority when aggregating non-fatal outcomes across multiple workspace manifests on BASE:
/// a real runtime failure in any affected crate outranks a compile error in another new crate.
fn base_outcome_rank(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::NoTestsMatched => 0,
        Outcome::Passed => 1,
        Outcome::CompileError => 2,
        Outcome::RuntimeFail => 3,
        _ => 4,
    }
}

fn run_across_manifests(
    wt_root: &Path,
    targets: &BTreeMap<PathBuf, ManifestTarget>,
    runner: RunnerKind,
    target_dir: &Path,
    locked: bool,
    timeout: Duration,
    require_all_pass: bool,
) -> Result<RunResult, String> {
    let mut total_run = 0usize;
    let mut combined = String::new();
    let mut best = Outcome::NoTestsMatched;

    for (manifest_rel, tgt) in targets {
        let work_dir = if manifest_rel.as_os_str().is_empty() { wt_root.to_path_buf() } else { wt_root.join(manifest_rel) };
        if !work_dir.join("Cargo.toml").exists() {
            // Manifest directory did not exist on BASE (new sub-crate added in HEAD -> CompileError).
            if require_all_pass {
                return Ok(RunResult { outcome: Outcome::InfraError, tests_run: total_run, output: format!("missing Cargo.toml in {}", work_dir.display()) });
            }
            if base_outcome_rank(Outcome::CompileError) > base_outcome_rank(best) {
                best = Outcome::CompileError;
            }
            continue;
        }
        let res = run_targeted(&work_dir, runner, &tgt.tests, tgt.doctests, target_dir, locked, timeout)?;
        total_run += res.tests_run;
        if !res.output.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&res.output);
        }
        match res.outcome {
            Outcome::Passed | Outcome::RuntimeFail | Outcome::CompileError | Outcome::NoTestsMatched => {
                if require_all_pass && res.outcome != Outcome::Passed {
                    return Ok(RunResult { outcome: res.outcome, tests_run: total_run, output: combined });
                }
                if base_outcome_rank(res.outcome) > base_outcome_rank(best) {
                    best = res.outcome;
                }
            }
            other => return Ok(RunResult { outcome: other, tests_run: total_run, output: combined }),
        }
    }

    let outcome = if require_all_pass { if best == Outcome::Passed && total_run > 0 { Outcome::Passed } else { Outcome::NoTestsMatched } } else { best };
    Ok(RunResult { outcome, tests_run: total_run, output: combined })
}

fn run_suite(wt_root: &Path, split: &crate::git_split::SplitResult, cfg: &CheckConfig, target_dir: &Path, require_all_pass: bool) -> Result<RunResult, String> {
    let mut total_run = 0usize;
    let mut combined = String::new();
    let mut best = Outcome::NoTestsMatched;

    if !split.manifest_targets.is_empty() {
        let rust_res = run_across_manifests(wt_root, &split.manifest_targets, cfg.runner, target_dir, cfg.locked, cfg.timeout, require_all_pass)?;
        total_run += rust_res.tests_run;
        combined.push_str(&rust_res.output);
        if require_all_pass && rust_res.outcome != Outcome::Passed {
            return Ok(rust_res);
        }
        if !matches!(rust_res.outcome, Outcome::Passed | Outcome::RuntimeFail | Outcome::CompileError | Outcome::NoTestsMatched) {
            return Ok(rust_res);
        }
        if base_outcome_rank(rust_res.outcome) > base_outcome_rank(best) {
            best = rust_res.outcome;
        }
    }

    if !split.py_test_files.is_empty() {
        let py_res = run_python_tests(wt_root, &split.py_test_files, cfg.timeout)?;
        total_run += py_res.tests_run;
        if !py_res.output.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str(&py_res.output);
        }
        if require_all_pass && py_res.outcome != Outcome::Passed {
            return Ok(RunResult { outcome: py_res.outcome, tests_run: total_run, output: combined });
        }
        if !matches!(py_res.outcome, Outcome::Passed | Outcome::RuntimeFail | Outcome::CompileError | Outcome::NoTestsMatched) {
            return Ok(RunResult { outcome: py_res.outcome, tests_run: total_run, output: combined });
        }
        if base_outcome_rank(py_res.outcome) > base_outcome_rank(best) {
            best = py_res.outcome;
        }
    }

    let outcome = if require_all_pass { if best == Outcome::Passed && total_run > 0 { Outcome::Passed } else { Outcome::NoTestsMatched } } else { best };
    Ok(RunResult { outcome, tests_run: total_run, output: combined })
}

fn git_apply(wt: &Path, patch_path: &Path) -> Result<Result<(), String>, String> {
    let out = Command::new("git")
        .current_dir(wt)
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("apply")
        .arg(patch_path)
        .output()
        .map_err(|e| format!("spawn git apply: {e}"))?;
    if out.status.success() { Ok(Ok(())) } else { Ok(Err(String::from_utf8_lossy(&out.stderr).trim().to_string())) }
}

fn finish(mut verdict: Verdict, t0: Instant, ok: bool, reason: impl Into<String>) -> Verdict {
    verdict.ok = ok;
    verdict.reason = reason.into();
    verdict.elapsed_secs = t0.elapsed().as_secs_f64();
    verdict
}

/// Execute the deterministic RED->GREEN counterfactual causal check.
pub fn run_causal_check(cfg: &CheckConfig) -> Result<Verdict, String> {
    let t0 = Instant::now();
    let mode = match cfg.mode {
        Some(m) => m,
        None => infer_mode(&cfg.repo, &cfg.base, &cfg.head)?,
    };

    let split = split_diff(&cfg.repo, &cfg.base, &cfg.head)?;

    let mut affected_display = split.affected_tests.clone();
    affected_display.extend(split.py_test_files.iter().cloned());

    let mut verdict = Verdict {
        mode,
        base: cfg.base.clone(),
        head: cfg.head.clone(),
        runner: cfg.runner.as_str().to_string(),
        affected_tests: affected_display,
        doctests_touched: split.doctests_touched,
        code_files_touched: split.code_files.clone(),
        test_files_touched: split.test_files.clone(),
        base_outcome: Outcome::NotRun,
        head_outcome: Outcome::NotRun,
        base_tests_run: 0,
        head_tests_run: 0,
        coverage: None,
        ok: false,
        reason: String::new(),
        elapsed_secs: 0.0,
    };

    if split.test_patch.trim().is_empty() && split.code_files.is_empty() {
        verdict.base_outcome = Outcome::Skipped;
        verdict.head_outcome = Outcome::Skipped;
        return Ok(finish(verdict, t0, true, "No Rust or tools source/test changes in range (docs/manifests-only change)."));
    }

    let has_targets = !split.affected_tests.is_empty() || split.doctests_touched || !split.py_test_files.is_empty();
    if matches!(mode, Mode::Refactor | Mode::Perf) && (split.test_patch.trim().is_empty() || !has_targets) {
        if !split.verifier_files.is_empty() {
            verdict.base_outcome = Outcome::NoTestsMatched;
            return Ok(finish(
                verdict,
                t0,
                false,
                format!(
                    "{mode} mode cannot exempt verifier/gate code changes ({}) without a runnable test target; add a planted-fault/unit test proving the check rejects bad inputs.",
                    split.verifier_files.join(", ")
                ),
            ));
        }
        verdict.base_outcome = Outcome::SkippedNoTestDiff;
        verdict.head_outcome = Outcome::SkippedNoTestDiff;
        let detail = if split.test_patch.trim().is_empty() {
            "no test diff"
        } else {
            "test helper/fixture diff only (no named #[test], doctest, or Python unittest target)"
        };
        return Ok(finish(verdict, t0, true, format!("{mode} commit with {detail}; existing test suite covers invariants.")));
    }

    if split.test_patch.trim().is_empty() || !has_targets {
        verdict.base_outcome = Outcome::NoTestsMatched;
        return Ok(finish(
            verdict,
            t0,
            false,
            format!(
                "mode={mode} requires at least one added/modified test or doctest as a causal witness (if this is not a bug fix, declare `Causal-Mode: api|refactor|perf` in the commit message or PR body)."
            ),
        ));
    }

    let mut scratch = ScratchWorktrees::new(&cfg.repo)?;
    let wt_base = scratch.add("wt-base", &cfg.base)?;
    let patch_path = scratch.root().join("test.patch");
    fs::write(&patch_path, &split.test_patch).map_err(|e| format!("write test.patch: {e}"))?;

    if let Err(stderr) = git_apply(&wt_base, &patch_path)? {
        verdict.base_outcome = Outcome::PatchConflict;
        return Ok(finish(verdict, t0, false, format!("test_diff did not apply cleanly onto {}: {stderr}", cfg.base)));
    }

    let base_target = cfg.target_dir.join("base");
    let head_target = cfg.target_dir.join("head");
    let mut base_res = run_suite(&wt_base, &split, cfg, &base_target, false)?;
    let mut used_integration_fallback = false;
    if mode == Mode::Fix
        && base_res.outcome == Outcome::CompileError
        && let Some(int_split) = split.integration_only()
    {
        let wt_base_int = scratch.add("wt-base-int", &cfg.base)?;
        let int_patch_path = scratch.root().join("int-test.patch");
        fs::write(&int_patch_path, &int_split.test_patch).map_err(|e| format!("write int-test.patch: {e}"))?;
        if git_apply(&wt_base_int, &int_patch_path)?.is_ok() {
            let base_int_target = cfg.target_dir.join("base-int");
            let int_res = run_suite(&wt_base_int, &int_split, cfg, &base_int_target, false)?;
            if matches!(int_res.outcome, Outcome::RuntimeFail | Outcome::Passed) {
                base_res = int_res;
                used_integration_fallback = true;
            }
        }
    }
    verdict.base_outcome = base_res.outcome;
    verdict.base_tests_run = base_res.tests_run;

    let wt_head = scratch.add("wt-head", &cfg.head)?;
    let head_res = run_suite(&wt_head, &split, cfg, &head_target, true)?;
    verdict.head_outcome = head_res.outcome;
    verdict.head_tests_run = head_res.tests_run;

    let (ok, reason) = if head_res.outcome != Outcome::Passed || head_res.tests_run < 1 {
        (
            false,
            format!(
                "affected tests did not pass on {} (outcome={}, ran={}).\n{}",
                cfg.head,
                head_res.outcome,
                head_res.tests_run,
                tail_snippet(&head_res.output, 1000)
            ),
        )
    } else {
        match (mode, base_res.outcome) {
            (Mode::Fix, Outcome::RuntimeFail) => (
                true,
                if used_integration_fallback {
                    format!(
                        "Causal RED->GREEN confirmed via integration tests ({} integration test(s) failed at runtime on {} while inline unit-test hunks reshaped internal signatures; {} total affected test(s) passed on {}).",
                        base_res.tests_run, cfg.base, head_res.tests_run, cfg.head
                    )
                } else {
                    format!(
                        "Causal RED->GREEN confirmed ({} test(s) failed at runtime on {} and {} passed on {}).",
                        base_res.tests_run, cfg.base, head_res.tests_run, cfg.head
                    )
                },
            ),
            (Mode::Fix, Outcome::Passed) => (
                false,
                format!(
                    "No causal witness: affected test(s) {:?} ALREADY PASSED on {}! Add a test that fails on BASE before landing.",
                    split.affected_tests, cfg.base
                ),
            ),
            (Mode::Fix, Outcome::CompileError) => (
                false,
                format!(
                    "BASE + test_diff failed to compile (not a semantic RED witness). Test through the existing public API, or declare `Causal-Mode: api` (new public symbols) / `Causal-Mode: refactor` (reshaped signatures) in the commit message or PR body.\n{}",
                    tail_snippet(&base_res.output, 800)
                ),
            ),
            (Mode::Fix, Outcome::InfraError) => (
                false,
                format!(
                    "BASE + test_diff hit an infrastructure error before running targeted tests (not a semantic RED witness).\n{}",
                    tail_snippet(&base_res.output, 800)
                ),
            ),
            (Mode::Fix, other) => (false, format!("BASE + test_diff did not produce a runtime failure witness (outcome={other}).")),
            (Mode::Api, Outcome::RuntimeFail) => {
                (true, format!("Causal RED->GREEN confirmed for api commit ({} ran on BASE, {} passed on HEAD).", base_res.tests_run, head_res.tests_run))
            }
            (Mode::Api, Outcome::CompileError) => (
                true,
                format!(
                    "New API verified (BASE+test_diff compile-gated as expected; {} test(s) passed on {}). Pair with diff coverage and semantic fault planting.",
                    head_res.tests_run, cfg.head
                ),
            ),
            (Mode::Api, Outcome::Passed) => {
                (false, format!("No causal witness: api commit's tests {:?} ALREADY PASSED on {}!", split.affected_tests, cfg.base))
            }
            (Mode::Api, other) => (false, format!("Unexpected BASE outcome for api commit: {other}.")),
            (Mode::Perf | Mode::Refactor, Outcome::RuntimeFail | Outcome::Passed) => {
                (true, format!("{mode} commit verified (base={}, head=PASSED, ran={}).", base_res.outcome, head_res.tests_run))
            }
            (Mode::Refactor, Outcome::CompileError) => (
                true,
                format!(
                    "refactor commit verified (BASE+test_diff compile-gated after symbol/signature reshape; {} test(s) passed on {}).",
                    head_res.tests_run, cfg.head
                ),
            ),
            (Mode::Perf | Mode::Refactor, other) => (false, format!("Unexpected BASE outcome for {mode} commit: {other}.")),
        }
    };
    verdict.ok = ok;
    verdict.reason = reason;

    if verdict.ok && (cfg.coverage || cfg.lcov_file.is_some()) && !split.added_code_lines.is_empty() {
        let lcov_text = if let Some(ref path) = cfg.lcov_file {
            fs::read_to_string(path).map_err(|e| format!("read --lcov-file {}: {e}", path.display()))?
        } else {
            let cov_target = cfg.target_dir.join("cov");
            collect_lcov(&wt_head, &split.code_manifest_dirs, &cov_target, cfg.locked, cfg.timeout)?
        };
        let report = evaluate_diff_coverage(&lcov_text, &[&wt_head, &cfg.repo], &split.added_code_lines)?;
        let complete = report.is_complete();
        if !complete {
            verdict.ok = false;
            verdict.reason = format!(
                "Diff coverage incomplete: {}/{} added executable line(s) covered; uncovered: {:?}",
                report.covered_lines, report.instrumented_lines, report.uncovered
            );
        }
        verdict.coverage = Some(report);
    }

    verdict.elapsed_secs = t0.elapsed().as_secs_f64();
    Ok(verdict)
}
