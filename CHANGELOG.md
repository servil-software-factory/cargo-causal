# Changelog

All notable changes to `cargo-causal` are documented in this file.

## Unreleased

### Added
- Zero-dependency Rust implementation (`#![forbid(unsafe_code)]`, Rust edition 2024) of deterministic RED→GREEN counterfactual commit verification (Servil Software Factory Manual — Chapter 2).
- Rust-aware diff splitter (`git_split.rs`) supporting `tests/**`, `benches/**`, inline `#[cfg(test)]` / `#[test]` items via a comment/string/raw-string-aware brace tracker, `///` and `//!` doctest fences (`compile_fail` and doc examples), `-U1` context-anchored patch extraction, and exact `#[test]` header name extraction.
- Multi-manifest sub-crate grouping by nearest enclosing `Cargo.toml` (works on single crates, Cargo workspaces, and multi-manifest repositories).
- Support for both `cargo nextest` and `cargo test` (`--list` + `--exact` leaf filtering), isolated detached Git worktrees with RAII cleanup, Unix `process_group(0)` timeout reaping, and strict outcome classification (`RUNTIME_FAIL`, `PASSED`, `COMPILE_ERROR`, `NO_TESTS_MATCHED`, `INFRA_ERROR`, `TIMEOUT`).
- Honest commit modes (`fix`, `api`, `perf`, `refactor`) and automatic strictest-mode `Causal-Mode:` commit trailer resolution across commit ranges.
- `--json`, `--summary-file <PATH>`, and `--github-step-summary` verdict outputs for CI and landing gates.
- Diff-scoped LCOV line coverage verification (`--coverage` via `cargo llvm-cov --lcov`, or `--lcov-file <PATH>` for pre-generated LCOV reports), reporting covered/instrumented added executable lines and failing closed on uncovered diff lines.
- Reproducible crate packaging script (`tools/crates-release.sh`) pinned via `tools/release.toolchain` (`rustc 1.99.1`), 12 end-to-end self-test scenarios, and 6 planted-fault controls (`tools/controls.py`).
