//! Zero-dependency diff-scoped LCOV line coverage verifier (`--coverage` / `--lcov-file`).
//!
//! Maps LCOV `SF:` / `DA:<line>,<hits>` records onto added/modified production lines
//! from `git_split`, verifying that new executable code actually executed under tests
//! (especially important for `--mode api` commits where `BASE + test_diff` is compile-gated).

use crate::selector::run_with_timeout_parts;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Diff-scoped line coverage summary for added/modified production code lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffCoverageReport {
    /// Added/modified production lines present in LCOV `DA:` records (executable lines).
    pub instrumented_lines: usize,
    /// Subset of `instrumented_lines` with hit count > 0.
    pub covered_lines: usize,
    /// Sorted `path:line` list of added/modified instrumented lines with 0 hits.
    pub uncovered: Vec<String>,
}

impl DiffCoverageReport {
    pub fn is_complete(&self) -> bool {
        self.uncovered.is_empty()
    }
}

fn normalize_slashes(s: &str) -> String {
    s.replace('\\', "/")
}

fn normalize_lcov_path(raw: &str, roots: &[PathBuf]) -> String {
    let trimmed = normalize_slashes(raw.trim());
    for root in roots {
        let mut prefix = normalize_slashes(&root.to_string_lossy());
        if !prefix.ends_with('/') {
            prefix.push('/');
        }
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            return rest.trim_start_matches("./").to_string();
        }
    }
    trimmed.trim_start_matches("./").to_string()
}

/// Parse LCOV `SF:` / `DA:` records into `repo-relative path -> (1-indexed line -> merged hits)`.
/// Multiple `SF:` sections for the same file are merged by saturating addition so
/// multi-crate / multi-binary LCOV files combine cleanly.
pub fn parse_lcov(lcov: &str, candidate_roots: &[&Path]) -> BTreeMap<String, BTreeMap<usize, u64>> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for r in candidate_roots {
        roots.push(r.to_path_buf());
        if let Ok(canon) = fs::canonicalize(r) {
            if !roots.contains(&canon) {
                roots.push(canon);
            }
        }
    }
    // Prefer longer prefixes first when stripping nested roots.
    roots.sort_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));

    let mut files: BTreeMap<String, BTreeMap<usize, u64>> = BTreeMap::new();
    let mut current: Option<String> = None;

    for raw_line in lcov.lines() {
        let line = raw_line.trim();
        if let Some(sf) = line.strip_prefix("SF:") {
            let rel = normalize_lcov_path(sf, &roots);
            current = if rel.is_empty() { None } else { Some(rel) };
        } else if line == "end_of_record" {
            current = None;
        } else if let Some(da) = line.strip_prefix("DA:") {
            let Some(ref path) = current else { continue };
            let mut parts = da.split(',');
            let Some(ln_str) = parts.next() else { continue };
            let Some(hits_str) = parts.next() else { continue };
            if let (Ok(ln), Ok(hits)) = (ln_str.trim().parse::<usize>(), hits_str.trim().parse::<u64>()) {
                let entry = files.entry(path.clone()).or_default();
                let count = entry.entry(ln).or_insert(0);
                *count = count.saturating_add(hits);
            }
        }
    }
    files
}

/// Intersect `added_code_lines` with parsed LCOV data.
///
/// Fails closed with `Err(...)` if `added_code_lines` is non-empty yet the LCOV
/// input contained zero `SF:`/`DA:` records (preventing a broken or empty LCOV
/// report from vacuously passing diff coverage).
pub fn evaluate_diff_coverage(
    lcov: &str,
    candidate_roots: &[&Path],
    added_code_lines: &BTreeMap<String, BTreeSet<usize>>,
) -> Result<DiffCoverageReport, String> {
    if added_code_lines.is_empty() {
        return Ok(DiffCoverageReport { instrumented_lines: 0, covered_lines: 0, uncovered: Vec::new() });
    }
    let parsed = parse_lcov(lcov, candidate_roots);
    if parsed.is_empty() {
        return Err("LCOV coverage report contained no SF:/DA: line records; cannot verify diff coverage.".into());
    }

    let mut instrumented_lines = 0usize;
    let mut covered_lines = 0usize;
    let mut uncovered = Vec::new();

    for (rel_path, lines) in added_code_lines {
        let norm_rel = normalize_slashes(rel_path);
        let hits_map = if let Some(exact) = parsed.get(&norm_rel) {
            exact
        } else {
            // Fallback suffix match for external LCOV files recorded from another checkout path,
            // requiring a unique match so workspace crates sharing a tail path cannot collide.
            let suffix = format!("/{norm_rel}");
            let matches: Vec<(&String, &BTreeMap<usize, u64>)> = parsed.iter().filter(|(k, _)| k.ends_with(&suffix)).collect();
            match matches.as_slice() {
                [(_, v)] => *v,
                [] => {
                    return Err(format!("changed file {norm_rel:?} has no matching SF: record in LCOV coverage report; refusing to pass vacuously."));
                }
                many => {
                    let names: Vec<&str> = many.iter().map(|(k, _)| k.as_str()).collect();
                    return Err(format!("ambiguous LCOV path match for {norm_rel:?}: matched {names:?}."));
                }
            }
        };
        for &ln in lines {
            if let Some(&hits) = hits_map.get(&ln) {
                instrumented_lines += 1;
                if hits > 0 {
                    covered_lines += 1;
                } else {
                    uncovered.push(format!("{norm_rel}:{ln}"));
                }
            }
        }
    }

    Ok(DiffCoverageReport { instrumented_lines, covered_lines, uncovered })
}

/// Invoke `cargo llvm-cov --lcov` across the given enclosing manifest dirs in `wt_head`.
pub fn collect_lcov(wt_head: &Path, manifest_dirs: &BTreeSet<PathBuf>, target_dir: &Path, locked: bool, timeout: Duration) -> Result<String, String> {
    let available = Command::new("cargo").args(["llvm-cov", "--version"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !available {
        return Err("cargo-llvm-cov not found in PATH; install it (`cargo install cargo-llvm-cov`) or pass `--lcov-file <PATH>`.".into());
    }

    let mut combined = String::new();
    let dirs: Vec<PathBuf> = if manifest_dirs.is_empty() { vec![PathBuf::new()] } else { manifest_dirs.iter().cloned().collect() };

    for (idx, rel_dir) in dirs.into_iter().enumerate() {
        let work_dir = if rel_dir.as_os_str().is_empty() { wt_head.to_path_buf() } else { wt_head.join(&rel_dir) };
        if !work_dir.join("Cargo.toml").exists() {
            continue;
        }
        // Isolate per-manifest coverage target dir and clear stale `.profraw` before each run
        // so previous runs or other manifests cannot leak hits into this diff's report.
        let manifest_target = target_dir.join(format!("m{idx}"));
        let mut clean_cmd = Command::new("cargo");
        clean_cmd.current_dir(&work_dir).env("CARGO_TARGET_DIR", &manifest_target).args(["llvm-cov", "clean", "--workspace"]);
        let _ = run_with_timeout_parts(&mut clean_cmd, timeout);

        let mut cmd = Command::new("cargo");
        cmd.current_dir(&work_dir).env("CARGO_TARGET_DIR", &manifest_target).args(["llvm-cov", "--lcov"]);
        if locked {
            cmd.arg("--locked");
        }
        let (code, stdout, stderr, timed_out) = run_with_timeout_parts(&mut cmd, timeout)?;
        if timed_out {
            return Err(format!("cargo llvm-cov timed out after {}s in {}", timeout.as_secs(), work_dir.display()));
        }
        if code != Some(0) {
            return Err(format!("cargo llvm-cov failed (exit {:?}) in {}:\n{}", code, work_dir.display(), stderr.trim()));
        }
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stdout);
    }
    Ok(combined)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_covered_uncovered_and_ignores_non_instrumented_lines() {
        let lcov = "\
TN:
SF:/tmp/repo/src/lib.rs
DA:10,2
DA:11,0
DA:12,1
end_of_record
SF:/tmp/repo/src/lib.rs
DA:11,0
DA:12,3
end_of_record
";
        let mut added = BTreeMap::new();
        // Line 9 is a comment/blank (no DA record -> ignored); 10 & 12 hit; 11 missed.
        added.insert("src/lib.rs".to_string(), BTreeSet::from([9, 10, 11, 12]));
        let rep = evaluate_diff_coverage(lcov, &[Path::new("/tmp/repo")], &added).unwrap();
        assert_eq!(rep.instrumented_lines, 3);
        assert_eq!(rep.covered_lines, 2);
        assert_eq!(rep.uncovered, vec!["src/lib.rs:11"]);
        assert!(!rep.is_complete());
    }

    #[test]
    fn merges_multiple_sections_and_matches_external_checkout_suffix() {
        let lcov = "\
SF:/ci/other-workspace/src/lib.rs
DA:5,0
end_of_record
SF:/ci/other-workspace/src/lib.rs
DA:5,4
end_of_record
";
        let mut added = BTreeMap::new();
        added.insert("src/lib.rs".to_string(), BTreeSet::from([5]));
        let rep = evaluate_diff_coverage(lcov, &[Path::new("/local/repo")], &added).unwrap();
        assert_eq!(rep.instrumented_lines, 1);
        assert_eq!(rep.covered_lines, 1);
        assert!(rep.is_complete());
    }

    #[test]
    fn rejects_empty_lcov_when_code_changed() {
        let mut added = BTreeMap::new();
        added.insert("src/lib.rs".to_string(), BTreeSet::from([10]));
        let err = evaluate_diff_coverage("", &[Path::new("/tmp/repo")], &added).unwrap_err();
        assert!(err.contains("no SF:/DA:"));
    }

    #[test]
    fn rejects_changed_file_missing_from_lcov() {
        let lcov = "SF:/tmp/repo/src/other.rs\nDA:1,1\nend_of_record\n";
        let mut added = BTreeMap::new();
        added.insert("src/new_mod.rs".to_string(), BTreeSet::from([10]));
        let err = evaluate_diff_coverage(lcov, &[Path::new("/tmp/repo")], &added).unwrap_err();
        assert!(err.contains("no matching SF: record"));
    }

    #[test]
    fn rejects_ambiguous_suffix_match() {
        let lcov = "SF:/ci/crate_a/src/lib.rs\nDA:10,1\nend_of_record\nSF:/ci/crate_b/src/lib.rs\nDA:10,0\nend_of_record\n";
        let mut added = BTreeMap::new();
        added.insert("src/lib.rs".to_string(), BTreeSet::from([10]));
        let err = evaluate_diff_coverage(lcov, &[Path::new("/local/repo")], &added).unwrap_err();
        assert!(err.contains("ambiguous LCOV path match"));
    }
}
