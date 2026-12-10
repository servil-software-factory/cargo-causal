# cargo-causal

**Causal Testing for Rust and Cargo:** deterministic RED→GREEN counterfactual commit verification with **zero third-party runtime dependencies** and `#![forbid(unsafe_code)]`.

Implements Half 1 of [Servil Software Factory Manual — Chapter 2: Causal Testing](https://github.com/servil-software-factory/.github/blob/main/manual/02-causal-testing.md):

1. Splits `BASE..HEAD` mechanically into **`test_diff`** (whole test files under `tests/**` / `benches/**`, inline `#[cfg(test)]` / `#[test]` spans inside `src/**` parsed with a comment/string/raw-string-aware Rust brace tracker, and `/// ```...` / `//! ```...` doctest fences) vs **`code_diff`**.
2. Checks out an isolated detached Git worktree at `BASE` (always cleaned up via RAII `Drop`) and applies **only `test_diff`**.
3. Runs **only the added/modified tests** (via `cargo nextest` when installed, or `cargo test`) plus touched doctests on `BASE + test_diff` and strictly classifies the outcome:
   - `RUNTIME_FAIL` (genuine semantic RED witness)
   - `PASSED` (vacuous witness — already passed on `BASE`!)
   - `COMPILE_ERROR` (rejected in `--mode fix`, accepted in `--mode api` and `--mode refactor` when symbols/signatures are reshaped)
   - `NO_TESTS_MATCHED` (rejects `#[ignore]`d or zero-executed witnesses)
   - `INFRA_ERROR` (rejects 0-test runner/lockfile failures so they can never masquerade as a semantic RED witness)
   - `TIMEOUT` (bounded execution with clean child termination)
4. Runs the exact same targeted tests on `HEAD` and confirms **GREEN**.

Status: experimental (pre-1.0, dogfooded across `servil-software-factory` repositories). Zero third-party dependencies, `unsafe_code = "forbid"`, `clippy::cast_possible_truncation = "deny"`.

## Install

```sh
cargo install --path . --locked
```

## Usage

```sh
# Check HEAD against origin/main (auto-infers Causal-Mode trailer; defaults to fix):
cargo causal --base origin/main

# Explicit commit modes:
cargo causal --base HEAD~1 --mode fix       # requires RUNTIME_FAIL on BASE -> PASSED on HEAD
cargo causal --base HEAD~1 --mode api       # allows COMPILE_ERROR on BASE -> PASSED on HEAD
cargo causal --base HEAD~1 --mode perf      # allows no test diff, or verifies tests stay green
cargo causal --base HEAD~1 --mode refactor  # allows no test diff, or verifies compile_fail witness

# Machine-readable JSON verdict, diff line coverage, or GitHub Actions step summary:
cargo causal --base origin/main --locked --json
cargo causal --base origin/main --locked --coverage
cargo causal --base origin/main --locked --lcov-file lcov.info
cargo causal --base origin/main --locked --github-step-summary
cargo causal --base origin/main --locked --summary-file /tmp/causal.md

# Choose test runner explicitly (default: auto-detects nextest, falls back to cargo test):
cargo causal --base HEAD~1 --runner nextest
cargo causal --base HEAD~1 --runner cargo
```

### GitHub Actions example

```yaml
- name: Run causal check (BASE..HEAD)
  if: github.event_name == 'pull_request'
  run: cargo-causal --base "${{ github.event.pull_request.base.sha }}" --locked --github-step-summary
```

### Commit trailer (`Causal-Mode:`)

When `--mode` is omitted (`auto`), `cargo-causal` inspects non-merge commits in `BASE..HEAD` for a `Causal-Mode: fix|api|perf|refactor` trailer (also accepting aliases `bug`/`behavior`, `feature`, and `docs`/`tools`/`ci`) and applies the **strictest** mode in the range (`fix > api > perf > refactor`) so a trailing refactor commit cannot weaken an earlier fix in the same PR. If no commit in the range carries an explicit trailer, `cargo-causal` falls back to any `Causal-Mode:` line in the `CARGO_CAUSAL_PR_BODY` environment variable before defaulting to `fix`.

## Self-tests & planted-fault controls

```sh
cargo test --locked        # unit tests + 12 end-to-end scenarios against real temporary Git + Cargo repos
python3 tools/controls.py  # 6 planted-fault controls proving cargo-causal's own checks fail on bugs
```
