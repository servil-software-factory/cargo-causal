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
        "Outcome::Passed => {\n                    verdict.ok = false;\n                    verdict.reason = format!(\n                        \"No causal witness: affected test(s)",
        "Outcome::Passed => {\n                    verdict.ok = true;\n                    verdict.reason = format!(\n                        \"No causal witness: affected test(s)",
    ),
    (
        "misclassify-nextest-infra-error-as-runtime-fail",
        "src/selector.rs",
        "return (Outcome::InfraError, 0);\n    }\n    if text.contains(\"0 tests run\")",
        "return (Outcome::RuntimeFail, 0);\n    }\n    if text.contains(\"0 tests run\")",
    ),
    (
        "misclassify-cargo-test-infra-error-as-runtime-fail",
        "src/selector.rs",
        "if looks_like_compile_error(text) {\n            return (Outcome::CompileError, 0);\n        }\n        return (Outcome::InfraError, 0);\n    }\n    (Outcome::NoTestsMatched, 0)",
        "if looks_like_compile_error(text) {\n            return (Outcome::CompileError, 0);\n        }\n        return (Outcome::RuntimeFail, 0);\n    }\n    (Outcome::NoTestsMatched, 0)",
    ),
    (
        "ignore-compile-error-in-fix-mode",
        "src/lib.rs",
        "Outcome::CompileError => {\n                    verdict.ok = false;",
        "Outcome::CompileError => {\n                    verdict.ok = true;",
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
