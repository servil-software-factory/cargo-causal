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
use crate::selector::{RunResult, RunnerKind, run_targeted};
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
/// commits in `base..head`. Strictest mode wins (`fix > api > perf > refactor`)
/// so a trailing refactor commit cannot weaken an earlier fix in the same PR.
pub fn infer_mode(repo: &Path, base: &str, head: &str) -> Result<Mode, String> {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["log", "--no-merges", "--format=%B%x00", &format!("{base}..{head}")])
        .output()
        .map_err(|e| format!("spawn git log: {e}"))?;
    if !out.status.success() {
        return Err(format!("git log {base}..{head} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let commits: Vec<&str> = raw.split('\0').filter(|c| !c.trim().is_empty()).collect();
    if commits.is_empty() {
        let single = Command::new("git")
            .current_dir(repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["log", "-1", "--format=%B", head])
            .output()
            .map_err(|e| format!("spawn git log -1: {e}"))?;
        let msg = String::from_utf8_lossy(&single.stdout);
        return Ok(extract_causal_trailer(&msg).unwrap_or(Mode::Fix));
    }
    let mut strictest = Mode::Refactor;
    for msg in commits {
        let m = extract_causal_trailer(msg).unwrap_or(Mode::Fix);
        if m > strictest {
            strictest = m;
        }
    }
    Ok(strictest)
}

fn extract_causal_trailer(commit_msg: &str) -> Option<Mode> {
    for line in commit_msg.lines() {
        let trimmed = line.trim();
        if trimmed.len() > "causal-mode:".len() && trimmed[.."causal-mode:".len()].eq_ignore_ascii_case("causal-mode:") {
            let val = trimmed["causal-mode:".len()..].trim();
            if let Ok(m) = Mode::parse(val) {
                return Some(m);
            }
        }
    }
    None
}

fn tail_snippet(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars { s.to_string() } else { chars[chars.len() - max_chars..].iter().collect() }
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
    if targets.is_empty() {
        return Ok(RunResult { outcome: Outcome::NoTestsMatched, tests_run: 0, output: String::new() });
    }
    let mut total_run = 0usize;
    let mut combined = String::new();
    let mut saw_runtime_fail = false;
    let mut saw_compile_error = false;
    let mut saw_passed = false;

    for (manifest_rel, tgt) in targets {
        let work_dir = if manifest_rel.as_os_str().is_empty() { wt_root.to_path_buf() } else { wt_root.join(manifest_rel) };
        if !work_dir.join("Cargo.toml").exists() {
            // Manifest directory did not exist on BASE (new sub-crate added in HEAD -> CompileError).
            saw_compile_error = true;
            if require_all_pass {
                return Ok(RunResult { outcome: Outcome::InfraError, tests_run: total_run, output: format!("missing Cargo.toml in {}", work_dir.display()) });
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
            Outcome::Passed => saw_passed = true,
            Outcome::RuntimeFail => {
                saw_runtime_fail = true;
                if require_all_pass {
                    return Ok(RunResult { outcome: Outcome::RuntimeFail, tests_run: total_run, output: combined });
                }
            }
            Outcome::CompileError => {
                saw_compile_error = true;
                if require_all_pass {
                    return Ok(RunResult { outcome: Outcome::CompileError, tests_run: total_run, output: combined });
                }
            }
            Outcome::InfraError | Outcome::Timeout => {
                return Ok(RunResult { outcome: res.outcome, tests_run: total_run, output: combined });
            }
            Outcome::NoTestsMatched => {
                if require_all_pass {
                    return Ok(RunResult { outcome: Outcome::NoTestsMatched, tests_run: total_run, output: combined });
                }
            }
            other => {
                return Ok(RunResult { outcome: other, tests_run: total_run, output: combined });
            }
        }
    }

    let outcome = if require_all_pass {
        if saw_passed && !saw_runtime_fail && !saw_compile_error && total_run > 0 { Outcome::Passed } else { Outcome::NoTestsMatched }
    } else if saw_runtime_fail {
        // If at least one affected crate compiled on BASE and failed at runtime, that IS a true RED witness!
        Outcome::RuntimeFail
    } else if saw_compile_error {
        Outcome::CompileError
    } else if saw_passed {
        Outcome::Passed
    } else {
        Outcome::NoTestsMatched
    };
    Ok(RunResult { outcome, tests_run: total_run, output: combined })
}

/// Execute the deterministic RED->GREEN counterfactual causal check.
pub fn run_causal_check(cfg: &CheckConfig) -> Result<Verdict, String> {
    let t0 = Instant::now();
    let mode = match cfg.mode {
        Some(m) => m,
        None => infer_mode(&cfg.repo, &cfg.base, &cfg.head)?,
    };

    let split = split_diff(&cfg.repo, &cfg.base, &cfg.head)?;

    let mut verdict = Verdict {
        mode,
        base: cfg.base.clone(),
        head: cfg.head.clone(),
        runner: cfg.runner.as_str().to_string(),
        affected_tests: split.affected_tests.clone(),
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
        verdict.ok = true;
        verdict.reason = "No Rust source or test changes in range (docs/manifests/tools-only change).".into();
        verdict.elapsed_secs = t0.elapsed().as_secs_f64();
        return Ok(verdict);
    }

    if matches!(mode, Mode::Refactor | Mode::Perf) && split.test_patch.trim().is_empty() {
        verdict.base_outcome = Outcome::SkippedNoTestDiff;
        verdict.head_outcome = Outcome::SkippedNoTestDiff;
        verdict.ok = true;
        verdict.reason = format!("{mode} commit with no test diff; existing test suite covers invariants.");
        verdict.elapsed_secs = t0.elapsed().as_secs_f64();
        return Ok(verdict);
    }

    if split.test_patch.trim().is_empty() || (split.affected_tests.is_empty() && !split.doctests_touched) {
        verdict.base_outcome = Outcome::NoTestsMatched;
        verdict.ok = false;
        verdict.reason = format!("mode={mode} requires at least one added/modified test or doctest as a causal witness.");
        verdict.elapsed_secs = t0.elapsed().as_secs_f64();
        return Ok(verdict);
    }

    let mut scratch = ScratchWorktrees::new(&cfg.repo)?;
    let wt_base = scratch.add("wt-base", &cfg.base)?;
    let patch_path = scratch.root().join("test.patch");
    fs::write(&patch_path, &split.test_patch).map_err(|e| format!("write test.patch: {e}"))?;

    let apply_check = Command::new("git")
        .current_dir(&wt_base)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["apply", "--check"])
        .arg(&patch_path)
        .output()
        .map_err(|e| format!("spawn git apply --check: {e}"))?;
    if !apply_check.status.success() {
        verdict.base_outcome = Outcome::PatchConflict;
        verdict.ok = false;
        verdict.reason = format!("test_diff did not apply cleanly onto {}: {}", cfg.base, String::from_utf8_lossy(&apply_check.stderr).trim());
        verdict.elapsed_secs = t0.elapsed().as_secs_f64();
        return Ok(verdict);
    }

    let apply_run = Command::new("git")
        .current_dir(&wt_base)
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("apply")
        .arg(&patch_path)
        .output()
        .map_err(|e| format!("spawn git apply: {e}"))?;
    if !apply_run.status.success() {
        verdict.base_outcome = Outcome::PatchConflict;
        verdict.ok = false;
        verdict.reason = format!("git apply failed on {}: {}", cfg.base, String::from_utf8_lossy(&apply_run.stderr).trim());
        verdict.elapsed_secs = t0.elapsed().as_secs_f64();
        return Ok(verdict);
    }

    let base_target = cfg.target_dir.join("base");
    let head_target = cfg.target_dir.join("head");
    let base_res = run_across_manifests(&wt_base, &split.manifest_targets, cfg.runner, &base_target, cfg.locked, cfg.timeout, false)?;
    verdict.base_outcome = base_res.outcome;
    verdict.base_tests_run = base_res.tests_run;

    let wt_head = scratch.add("wt-head", &cfg.head)?;
    let head_res = run_across_manifests(&wt_head, &split.manifest_targets, cfg.runner, &head_target, cfg.locked, cfg.timeout, true)?;
    verdict.head_outcome = head_res.outcome;
    verdict.head_tests_run = head_res.tests_run;

    if head_res.outcome != Outcome::Passed || head_res.tests_run < 1 {
        verdict.ok = false;
        verdict.reason = format!(
            "affected tests did not pass on {} (outcome={}, ran={}).\n{}",
            cfg.head,
            head_res.outcome,
            head_res.tests_run,
            tail_snippet(&head_res.output, 1000)
        );
    } else {
        match mode {
            Mode::Fix => match base_res.outcome {
                Outcome::RuntimeFail => {
                    verdict.ok = true;
                    verdict.reason = format!(
                        "Causal RED->GREEN confirmed ({} test(s) failed at runtime on {} and {} passed on {}).",
                        base_res.tests_run, cfg.base, head_res.tests_run, cfg.head
                    );
                }
                Outcome::Passed => {
                    verdict.ok = false;
                    verdict.reason = format!(
                        "No causal witness: affected test(s) {:?} ALREADY PASSED on {}! Add a test that fails on BASE before landing.",
                        split.affected_tests, cfg.base
                    );
                }
                Outcome::CompileError => {
                    verdict.ok = false;
                    verdict.reason = format!(
                        "BASE + test_diff failed to compile (not a semantic RED witness). Test through the existing public API, or declare Causal-Mode: api if adding new public symbols.\n{}",
                        tail_snippet(&base_res.output, 800)
                    );
                }
                Outcome::InfraError => {
                    verdict.ok = false;
                    verdict.reason = format!(
                        "BASE + test_diff hit an infrastructure error before running targeted tests (not a semantic RED witness).\n{}",
                        tail_snippet(&base_res.output, 800)
                    );
                }
                other => {
                    verdict.ok = false;
                    verdict.reason = format!("BASE + test_diff did not produce a runtime failure witness (outcome={other}).");
                }
            },
            Mode::Api => match base_res.outcome {
                Outcome::RuntimeFail => {
                    verdict.ok = true;
                    verdict.reason =
                        format!("Causal RED->GREEN confirmed for api commit ({} ran on BASE, {} passed on HEAD).", base_res.tests_run, head_res.tests_run);
                }
                Outcome::CompileError => {
                    verdict.ok = true;
                    verdict.reason = format!(
                        "New API verified (BASE+test_diff compile-gated as expected; {} test(s) passed on {}). Pair with diff coverage and semantic fault planting.",
                        head_res.tests_run, cfg.head
                    );
                }
                Outcome::Passed => {
                    verdict.ok = false;
                    verdict.reason = format!("No causal witness: api commit's tests {:?} ALREADY PASSED on {}!", split.affected_tests, cfg.base);
                }
                other => {
                    verdict.ok = false;
                    verdict.reason = format!("Unexpected BASE outcome for api commit: {other}.");
                }
            },
            Mode::Perf | Mode::Refactor => match base_res.outcome {
                Outcome::RuntimeFail | Outcome::Passed => {
                    verdict.ok = true;
                    verdict.reason = format!("{mode} commit verified (base={}, head=PASSED, ran={}).", base_res.outcome, head_res.tests_run);
                }
                other => {
                    verdict.ok = false;
                    verdict.reason = format!("Unexpected BASE outcome for {mode} commit: {other}.");
                }
            },
        }
    }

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
