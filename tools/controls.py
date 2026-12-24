#!/usr/bin/env python3
"""Planted-fault controls for cargo-causal (Servil Software Factory Causal Testing)."""

import os
import shutil
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

CONTROLS = [
    (
        "accept-already-passed-as-ok",
        "src/lib.rs",
        "            (Mode::Fix, Outcome::Passed) => (\n                false,\n                format!(\n                    \"No causal witness: affected test(s)",
        "            (Mode::Fix, Outcome::Passed) => (\n                true,\n                format!(\n                    \"No causal witness: affected test(s)",
    ),
    (
        "misclassify-infra-error-as-runtime-fail",
        "src/selector.rs",
        "        if no_tests_hint {\n            return (Outcome::NoTestsMatched, 0);\n        }\n        return (Outcome::InfraError, 0);",
        "        if no_tests_hint {\n            return (Outcome::NoTestsMatched, 0);\n        }\n        return (Outcome::RuntimeFail, 0);",
    ),
    (
        "accept-nonzero-exit-with-zero-failed-as-passed",
        "src/selector.rs",
        "return if code == Some(0) { (Outcome::Passed, ran) } else { (Outcome::InfraError, ran) };",
        "return (Outcome::Passed, ran);",
    ),
    (
        "ignore-compile-error-in-fix-mode",
        "src/lib.rs",
        "            (Mode::Fix, Outcome::CompileError) => (\n                false,",
        "            (Mode::Fix, Outcome::CompileError) => (\n                true,",
    ),
    (
        "skip-doctest-detection",
        "src/git_split.rs",
        'if b.starts_with("```") {',
        "if false {",
    ),
    (
        "ignore-uncovered-diff-lines",
        "src/lib.rs",
        "let complete = report.is_complete();\n        if !complete {\n            verdict.ok = false;",
        "let complete = report.is_complete();\n        if !complete {\n            verdict.ok = true;",
    ),
    (
        "accept-helper-only-test-diff-in-fix-mode",
        "src/lib.rs",
        "    if matches!(mode, Mode::Refactor | Mode::Perf) && (split.test_patch.trim().is_empty() || !has_targets) {",
        "    if split.test_patch.trim().is_empty() || !has_targets {",
    ),
    (
        "misclassify-shipped-self-test-as-whole-test-file",
        "src/git_split.rs",
        "    if let Some(cfg_test) = parent_mod_cfg_test(repo, rev, rel_path) {\n        return cfg_test;\n    }",
        "    if rel_path.ends_with(\"_test.rs\") {\n        return true;\n    }",
    ),
    (
        "escalate-api-plus-fix-to-fix",
        "src/lib.rs",
        "            return Ok(if saw_api { Mode::Api } else { strictest });",
        "            return Ok(strictest);",
    ),
    (
        "escalate-untagged-docs-to-fix",
        "src/lib.rs",
        "                    if commit_touches_code_or_test(repo, sha)? {\n                        strictest = strictest.max(Mode::Fix);\n                    }",
        "                    strictest = strictest.max(Mode::Fix);",
    ),
    (
        "allow-docs-only-api-to-override-fix",
        "src/lib.rs",
        "                    if m == Mode::Api && commit_touches_code_or_test(repo, sha)? {\n                        saw_api = true;\n                    }",
        "                    if m == Mode::Api {\n                        saw_api = true;\n                    }",
    ),
    (
        "disable-integration-fallback-on-unit-reshape",
        "src/lib.rs",
        "    if mode == Mode::Fix\n        && base_res.outcome == Outcome::CompileError\n        && let Some(int_split) = split.integration_only()",
        "    if false && mode == Mode::Fix\n        && base_res.outcome == Outcome::CompileError\n        && let Some(int_split) = split.integration_only()",
    ),
    (
        "reject-causal-mode-trailing-note",
        "src/lib.rs",
        "        let tok = v.split_whitespace().next()?.trim_end_matches([',', ';', '.']);",
        "        let tok = v.trim();",
    ),
]


def run_tests(cwd, target_dir):
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = target_dir
    return subprocess.run(
        ["cargo", "test", "--locked"],
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )


def main():
    base_target = os.environ.get("CARGO_TARGET_DIR", os.path.join(ROOT, "target", "controls-base"))
    print("=== Baseline: cargo test --locked ===")
    base = run_tests(ROOT, base_target)
    if base.returncode != 0:
        print(base.stdout)
        print("FAIL: baseline tests failed!", file=sys.stderr)
        return 1
    print("PASS: baseline passed.\n")

    failures = []
    for name, rel_path, old, new in CONTROLS:
        tmp = tempfile.mkdtemp(prefix=f"cargo-causal-ctrl-{name}-")
        try:
            work = os.path.join(tmp, "repo")
            ctrl_target = os.path.join(tmp, "target")
            shutil.copytree(ROOT, work, ignore=shutil.ignore_patterns(".git", "target", "dist"))
            target = os.path.join(work, rel_path)
            with open(target, "r", encoding="utf-8") as fh:
                src = fh.read()
            if src.count(old) != 1:
                print(f"FAIL [{name}]: anchor not uniquely matched in {rel_path} (count={src.count(old)})", file=sys.stderr)
                failures.append(name)
                continue
            with open(target, "w", encoding="utf-8") as fh:
                fh.write(src.replace(old, new, 1))
            res = run_tests(work, ctrl_target)
            if res.returncode == 0:
                print(f"SURVIVED [{name}]: planted fault was NOT caught!", file=sys.stderr)
                failures.append(name)
            else:
                print(f"CAUGHT [{name}]: test suite failed as expected.")
        finally:
            shutil.rmtree(tmp, ignore_errors=True)

    if failures:
        print(f"\nFAIL: {len(failures)} control(s) survived: {failures}", file=sys.stderr)
        return 1
    print(f"\nPASS: all {len(CONTROLS)}/{len(CONTROLS)} planted-fault controls caught.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
