//! Rust-aware diff splitter separating `test_diff` from `code_diff`.
//!
//! Classifies:
//! - Whole test files (`tests/**`, `**/tests/**`, `benches/**`) as test diffs.
//! - Inside `src/**`: exact string/comment/raw-string-aware Rust span detection
//!   for `#[cfg(test)]` modules/items, `#[test]` / `#[cfg_attr(..., test)]` items,
//!   and doc-comment code fences (`/// ```...`, `//! ```...`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Targeted tests/doctests belonging to one enclosing `Cargo.toml` directory
/// (relative to the repository root; empty `PathBuf` means repo root).
#[derive(Clone, Debug, Default)]
pub struct ManifestTarget {
    pub tests: Vec<String>,
    pub doctests: bool,
}

/// Output of splitting `base..head` into test vs production code changes.
#[derive(Clone, Debug, Default)]
pub struct SplitResult {
    pub test_patch: String,
    pub affected_tests: Vec<String>,
    pub doctests_touched: bool,
    pub code_files: Vec<String>,
    pub test_files: Vec<String>,
    /// Affected tests and doctests grouped by nearest enclosing `Cargo.toml` dir
    /// (handles both Cargo workspaces and multi-manifest repos like `BLAKE3` + `threads/`).
    pub manifest_targets: BTreeMap<PathBuf, ManifestTarget>,
    /// Added/modified non-test, non-doc-comment, non-blank 1-indexed line numbers
    /// per changed production Rust file (for `--coverage` / `--lcov-file`).
    pub added_code_lines: BTreeMap<String, BTreeSet<usize>>,
    /// Enclosing `Cargo.toml` directories containing changed production code files.
    pub code_manifest_dirs: BTreeSet<PathBuf>,
    /// Added/modified Python `unittest` test files (`tools/**/test_*.py`, `*_test.py`).
    pub py_test_files: Vec<String>,
    /// Subset of `test_patch` containing only standalone Cargo integration/benchmark test
    /// files (`tests/**`, `**/tests/**`, `benches/**`) and Python test files (excluding
    /// inline `src/**` `#[cfg(test)]` hunks and doctests). Used as a `fix`-mode fallback
    /// when reshaped internal helper signatures cause `BASE + full_test_diff` to fail
    /// compilation even though integration tests provide a pure semantic `RED -> GREEN` witness.
    pub integration_test_patch: String,
    /// Per-manifest test targets belonging strictly to `integration_test_patch`.
    pub integration_manifest_targets: BTreeMap<PathBuf, ManifestTarget>,
    /// Changed verifier / gate implementation files that cannot be exempted by
    /// `Causal-Mode: refactor|perf` without a test diff.
    pub verifier_files: Vec<String>,
}

impl SplitResult {
    /// Return a standalone integration-test subset when `test_patch` mixes integration
    /// tests with inline `src/**` unit-test hunks or doctests.
    pub fn integration_only(&self) -> Option<Self> {
        if self.integration_test_patch.trim().is_empty()
            || self.integration_test_patch == self.test_patch
            || (self.integration_manifest_targets.is_empty() && self.py_test_files.is_empty())
        {
            return None;
        }
        let mut affected = BTreeSet::new();
        for tgt in self.integration_manifest_targets.values() {
            affected.extend(tgt.tests.iter().cloned());
        }
        Some(Self {
            test_patch: self.integration_test_patch.clone(),
            affected_tests: affected.into_iter().collect(),
            doctests_touched: false,
            code_files: self.code_files.clone(),
            test_files: self.test_files.clone(),
            manifest_targets: self.integration_manifest_targets.clone(),
            added_code_lines: BTreeMap::new(),
            code_manifest_dirs: BTreeSet::new(),
            py_test_files: self.py_test_files.clone(),
            integration_test_patch: String::new(),
            integration_manifest_targets: BTreeMap::new(),
            verifier_files: self.verifier_files.clone(),
        })
    }
}

/// Returns true if `rel_path` is a Cargo integration test or benchmark target.
pub fn is_cargo_test_target(rel_path: &str) -> bool {
    if !rel_path.ends_with(".rs") {
        return false;
    }
    rel_path.starts_with("tests/") || rel_path.contains("/tests/") || rel_path.starts_with("benches/") || rel_path.contains("/benches/")
}

/// Returns true if `rel_path` is a whole test file by path convention alone.
///
/// Shipped runtime self-test modules (`self_test.rs`) are never whole-test files;
/// for `src/**` files, `split_diff` prefers the actual `mod <name>;` declaration
/// in the enclosing parent module (`#[cfg(test)] mod ...;` vs unconditional `mod ...;`).
pub fn is_whole_test_file(rel_path: &str) -> bool {
    if !rel_path.ends_with(".rs") {
        return false;
    }
    if is_cargo_test_target(rel_path) {
        return true;
    }
    let name = Path::new(rel_path).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name == "self_test.rs" {
        return false;
    }
    rel_path.ends_with("_test.rs") || rel_path.ends_with("_tests.rs")
}

/// Returns true if the source file starts with an inner `#![cfg(test)]` attribute.
fn has_inner_cfg_test(src: &str) -> bool {
    for raw in src.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if !trimmed.starts_with("#![") {
            return false;
        }
        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.starts_with("#![cfg(test)]") || compact.starts_with("#![cfg(all(test,") || (compact.starts_with("#![cfg(all(") && compact.contains(",test"))
        {
            return true;
        }
    }
    false
}

/// If `line` declares an external module `mod <stem>;` (optionally prefixed by
/// visibility or inline attributes), returns the prefix before `mod`.
fn mod_decl_prefix<'a>(line: &'a str, stem: &str) -> Option<&'a str> {
    let code = line.split("//").next().unwrap_or("").trim();
    let without_semi = code.strip_suffix(';')?.trim_end();
    let before_stem = without_semi.strip_suffix(stem)?;
    if before_stem.is_empty() || !before_stem.ends_with(char::is_whitespace) {
        return None;
    }
    let before_mod_ws = before_stem.trim_end();
    let prefix = before_mod_ws.strip_suffix("mod")?;
    if !prefix.is_empty() {
        let prev = prefix.as_bytes()[prefix.len() - 1];
        if is_ident_char(prev) {
            return None;
        }
        let trimmed_prefix = prefix.trim();
        // Reject non-declaration statements such as `use ... mod foo;`.
        if trimmed_prefix.starts_with("use ") || trimmed_prefix.starts_with("extern ") || trimmed_prefix.starts_with("fn ") {
            return None;
        }
    }
    Some(prefix)
}

/// Inspect the enclosing parent module (`lib.rs`, `main.rs`, `mod.rs`, or
/// `<dir>.rs`) at `rev` for `mod <stem>;` and report whether that declaration
/// is gated by `#[cfg(test)]` (`Some(true)`) or unconditional (`Some(false)`).
fn parent_mod_cfg_test(repo: &Path, rev: &str, rel_path: &str) -> Option<bool> {
    let p = Path::new(rel_path);
    let stem = p.file_stem()?.to_str()?;
    if matches!(stem, "lib" | "main" | "mod") {
        return None;
    }
    let dir = p.parent()?;
    let mut candidates: Vec<String> = Vec::with_capacity(4);
    for name in ["lib.rs", "main.rs", "mod.rs"] {
        let cand = if dir.as_os_str().is_empty() { PathBuf::from(name) } else { dir.join(name) };
        candidates.push(cand.to_string_lossy().replace('\\', "/"));
    }
    if let (Some(grand), Some(dir_name)) = (dir.parent(), dir.file_name().and_then(|s| s.to_str())) {
        let sibling = if grand.as_os_str().is_empty() { PathBuf::from(format!("{dir_name}.rs")) } else { grand.join(format!("{dir_name}.rs")) };
        candidates.push(sibling.to_string_lossy().replace('\\', "/"));
    }

    for parent_rel in candidates {
        let Some(parent_src) = git_show_file(repo, rev, &parent_rel) else {
            continue;
        };
        let lines: Vec<&str> = parent_src.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            let Some(prefix) = mod_decl_prefix(line, stem) else {
                continue;
            };
            if prefix.split("#[").skip(1).any(|part| is_cfg_test_attr(&format!("#[{part}"))) {
                return Some(true);
            }
            let mut j = idx;
            let mut attr_acc = String::new();
            let mut in_multiline_attr = false;
            while j > 0 {
                j -= 1;
                let prev = lines[j].trim();
                if in_multiline_attr {
                    attr_acc.insert_str(0, prev);
                    if prev.starts_with("#[") {
                        if is_cfg_test_attr(&attr_acc) {
                            return Some(true);
                        }
                        attr_acc.clear();
                        in_multiline_attr = false;
                    }
                    continue;
                }
                if prev.is_empty() || prev.starts_with("//") {
                    continue;
                }
                if prev.starts_with("#[") {
                    if is_cfg_test_attr(prev) {
                        return Some(true);
                    }
                    continue;
                }
                if prev.ends_with(']') && !prev.contains(';') && !prev.contains('{') && !prev.contains('}') {
                    attr_acc.clear();
                    attr_acc.push_str(prev);
                    in_multiline_attr = true;
                    continue;
                }
                break;
            }
            return Some(false);
        }
    }
    None
}

/// Ground-truth determination of whether `rel_path` is a whole-test Rust file.
fn is_whole_test_rust_file(repo: &Path, rev: &str, rel_path: &str, src: Option<&str>) -> bool {
    if is_cargo_test_target(rel_path) {
        return true;
    }
    if src.is_some_and(has_inner_cfg_test) {
        return true;
    }
    if let Some(cfg_test) = parent_mod_cfg_test(repo, rev, rel_path) {
        return cfg_test;
    }
    if !is_whole_test_file(rel_path) {
        return false;
    }
    // Fallback when no parent `mod` declaration is found: a file containing an
    // internal `#[cfg(test)]` block is a mixed production+test file, not whole-test.
    !src.is_some_and(|s| s.lines().any(|l| is_cfg_test_attr(l.trim())))
}

/// Returns true if `rel_path` is a Rust source file.
pub fn is_rust_file(rel_path: &str) -> bool {
    rel_path.ends_with(".rs")
}

/// Returns true if `rel_path` is a Python `unittest` test file.
pub fn is_python_test_file(rel_path: &str) -> bool {
    if !rel_path.ends_with(".py") {
        return false;
    }
    let name = Path::new(rel_path).file_name().and_then(|s| s.to_str()).unwrap_or("");
    name.starts_with("test_") || name.ends_with("_test.py") || name.ends_with("_tests.py") || rel_path.starts_with("tests/") || rel_path.contains("/tests/")
}

/// Returns true if `rel_path` is a non-test Python source file under `tools/`.
pub fn is_python_code_file(rel_path: &str) -> bool {
    rel_path.ends_with(".py") && rel_path.starts_with("tools/") && !is_python_test_file(rel_path)
}

/// Returns true if `rel_path` is verifier or gate code where `Causal-Mode: refactor|perf`
/// must not exempt changes that lack a runnable test target (BLAKE3 #634 / New-Surface QA Contract).
pub fn is_gate_or_verifier_code(rel_path: &str) -> bool {
    if is_python_test_file(rel_path) || is_whole_test_file(rel_path) {
        return false;
    }
    if (rel_path.starts_with("tools/verify/") && (rel_path.ends_with(".py") || rel_path.ends_with(".sh")))
        || (rel_path.starts_with("tools/gen_") && rel_path.ends_with(".py"))
        || (rel_path.starts_with("tools/") && rel_path.ends_with(".sh"))
    {
        return true;
    }
    if matches!(
        rel_path,
        "tools/land.py"
            | "tools/counts.py"
            | "tools/unsafe_reasons.py"
            | "tools/api.py"
            | "tools/stack_budget.py"
            | "tools/dependency_policy.py"
            | "tools/release-check.py"
            | "tools/release_artifacts.py"
            | "tools/check-waker-order.py"
            | "tools/pipeline_model_controls.py"
    ) {
        return true;
    }
    rel_path.ends_with(".rs") && (rel_path.contains("/verify") || rel_path.contains("verifier"))
}

/// Returns true if `rel_path` is a code or test file tracked by `split_diff`
/// (Rust sources, Python tests/tools, or verifier/gate shell scripts).
pub fn is_tracked_code_or_test_path(rel_path: &str) -> bool {
    is_rust_file(rel_path) || is_python_test_file(rel_path) || is_python_code_file(rel_path) || is_gate_or_verifier_code(rel_path)
}

/// Line-level classification of a Rust source file into test-only lines
/// (`#[cfg(test)]` blocks, `#[test]` items), doc-comment lines, and doctest fence lines.
#[derive(Clone, Debug, Default)]
pub struct RustLineMap {
    /// 1-indexed line numbers inside `#[cfg(test)]` or `#[test]` items.
    pub test_lines: HashSet<usize>,
    /// 1-indexed line numbers that are doc comments (`///` or `//!`).
    pub doc_comment_lines: HashSet<usize>,
    /// 1-indexed line numbers inside doc-comment code fences (`/// ```...` or `//! ```...`).
    pub doctest_lines: HashSet<usize>,
    /// 1-indexed line numbers containing only whitespace.
    blank_lines: HashSet<usize>,
    /// Map from 1-indexed line number to enclosing `#[test]` function name (if any).
    pub test_fn_by_line: Vec<Option<String>>,
}

impl RustLineMap {
    fn is_non_prod(&self, ln: usize) -> bool {
        self.test_lines.contains(&ln) || self.doc_comment_lines.contains(&ln) || self.blank_lines.contains(&ln)
    }
}

/// Scan a Rust file with string/char/raw-string/comment-aware brace tracking
/// to find all `#[cfg(test)]` items, `#[test]` functions, and doctest fences.
pub fn analyze_rust_file(src: &str) -> RustLineMap {
    let lines: Vec<&str> = src.lines().collect();
    let n = lines.len();
    let mut map = RustLineMap {
        test_lines: HashSet::new(),
        doc_comment_lines: HashSet::new(),
        doctest_lines: HashSet::new(),
        blank_lines: HashSet::new(),
        test_fn_by_line: vec![None; n + 1],
    };

    // Pass 1: Detect blank lines, doc-comment lines, and doc-comment code fences (`///` or `//!`).
    let mut in_doc_fence = false;
    for (idx, line) in lines.iter().enumerate() {
        let ln = idx + 1;
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            map.blank_lines.insert(ln);
        }
        let doc_body = trimmed.strip_prefix("///").or_else(|| trimmed.strip_prefix("//!"));
        if let Some(body) = doc_body {
            map.doc_comment_lines.insert(ln);
            let b = body.trim_start();
            if b.starts_with("```") {
                map.doctest_lines.insert(ln);
                in_doc_fence = !in_doc_fence;
            } else if in_doc_fence {
                map.doctest_lines.insert(ln);
            }
        } else {
            in_doc_fence = false;
        }
    }

    // Pass 2: Brace-depth tracking per line (ignoring strings, raw strings, char literals, comments).
    let line_deltas = compute_brace_deltas(&lines);

    // Pass 3: Identify `#[cfg(test)]`, `#[test]`, `#[*::test]`, and `#[cfg_attr(..., test)]` spans.
    let mut i = 0usize;
    let mut depth = 0i32;
    while i < n {
        let trimmed = lines[i].trim();
        let is_cfg_test = is_cfg_test_attr(trimmed);
        let is_test = is_test_attr(trimmed);
        if is_cfg_test || is_test {
            let span = scan_annotated_item_span(&lines, &line_deltas, i, n, depth, is_test, true);
            for k in i..span.end {
                map.test_lines.insert(k + 1);
                if span.mark_test_fn
                    && let Some(ref name) = span.fn_name
                {
                    map.test_fn_by_line[k + 1] = Some(name.clone());
                }
            }
            // If this was a `#[cfg(test)] mod ...` block (not a single `#[test] fn`),
            // index individual `#[test] fn` items inside it accurately!
            if is_cfg_test && !span.mark_test_fn {
                index_nested_test_fns(&lines, &line_deltas, i, span.end, &mut map.test_fn_by_line);
            }
            depth = span.final_depth;
            i = span.end;
            continue;
        }
        depth += line_deltas[i].1;
        i += 1;
    }

    map
}

struct ItemSpan {
    end: usize,
    final_depth: i32,
    fn_name: Option<String>,
    mark_test_fn: bool,
}

/// Walk forward from an annotated item's first attribute line through stacked attributes and
/// signature until the item terminates at a balanced `{ ... }` block (or `;` when `allow_semicolon`).
fn scan_annotated_item_span(
    lines: &[&str],
    deltas: &[(i32, i32, bool)],
    start: usize,
    limit: usize,
    start_depth: i32,
    initial_is_test: bool,
    allow_semicolon: bool,
) -> ItemSpan {
    let mut j = start;
    let mut cur_depth = start_depth;
    let mut saw_open = false;
    let mut fn_name = None;
    let mut mark_test_fn = initial_is_test;

    while j < limit {
        let lt = lines[j].trim();
        // Inspect item attributes & signature ONLY before the opening `{` so nested helper `fn`s
        // or `#[test]` items inside a `#[cfg(test)] mod` are not attributed to the outer `mod`.
        if !saw_open {
            if is_test_attr(lt) {
                mark_test_fn = true;
            }
            if fn_name.is_none() {
                fn_name = extract_fn_name(lt);
            }
        }
        let (min_after_open, delta, had_open) = deltas[j];
        if had_open {
            saw_open = true;
        }
        let next_depth = cur_depth + delta;
        if saw_open && next_depth <= start_depth && min_after_open <= start_depth {
            return ItemSpan { end: j + 1, final_depth: next_depth, fn_name, mark_test_fn };
        }
        if allow_semicolon && !saw_open && lt.ends_with(';') && !lt.starts_with('#') && !lt.starts_with("//") {
            return ItemSpan { end: j + 1, final_depth: next_depth, fn_name, mark_test_fn };
        }
        cur_depth = next_depth;
        j += 1;
    }
    ItemSpan { end: j, final_depth: cur_depth, fn_name, mark_test_fn }
}

fn index_nested_test_fns(lines: &[&str], deltas: &[(i32, i32, bool)], start: usize, end: usize, out: &mut [Option<String>]) {
    let mut i = start;
    let mut depth = 0i32;
    while i < end {
        if is_test_attr(lines[i].trim()) {
            let span = scan_annotated_item_span(lines, deltas, i, end, depth, true, false);
            if let Some(name) = span.fn_name {
                for k in i..span.end {
                    out[k + 1] = Some(name.clone());
                }
            }
            depth = span.final_depth;
            i = span.end;
            continue;
        }
        depth += deltas[i].1;
        i += 1;
    }
}

/// Returns `(min_depth_after_open_relative_to_start_of_line, net_brace_delta, saw_open_brace)` per line,
/// accurately skipping `//` comments, nested `/* ... */` block comments, `"..."` strings,
/// `r#"..."#` raw strings, and char literals `'x'`.
fn compute_brace_deltas(lines: &[&str]) -> Vec<(i32, i32, bool)> {
    let mut out = Vec::with_capacity(lines.len());
    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut raw_hashes: Option<usize> = None;

    for line in lines {
        let b = line.as_bytes();
        let len = b.len();
        let mut idx = 0usize;
        let mut delta = 0i32;
        let mut min_after_open = i32::MAX;
        let mut saw_open = false;

        while idx < len {
            if block_comment_depth > 0 {
                if idx + 1 < len && b[idx] == b'/' && b[idx + 1] == b'*' {
                    block_comment_depth += 1;
                    idx += 2;
                } else if idx + 1 < len && b[idx] == b'*' && b[idx + 1] == b'/' {
                    block_comment_depth -= 1;
                    idx += 2;
                } else {
                    idx += 1;
                }
                continue;
            }
            if let Some(hashes) = raw_hashes {
                if b[idx] == b'"' && idx + hashes < len && b[idx + 1..=idx + hashes].iter().all(|&c| c == b'#') {
                    raw_hashes = None;
                    idx += 1 + hashes;
                } else {
                    idx += 1;
                }
                continue;
            }
            if in_string {
                if b[idx] == b'\\' {
                    idx += 2;
                } else if b[idx] == b'"' {
                    in_string = false;
                    idx += 1;
                } else {
                    idx += 1;
                }
                continue;
            }

            // Line comment
            if idx + 1 < len && b[idx] == b'/' && b[idx + 1] == b'/' {
                break;
            }
            // Block comment start
            if idx + 1 < len && b[idx] == b'/' && b[idx + 1] == b'*' {
                block_comment_depth = 1;
                idx += 2;
                continue;
            }
            // Raw string start: r#"..."# or br#"..."# or cr#"..."#
            if (b[idx] == b'r' || ((b[idx] == b'b' || b[idx] == b'c') && idx + 1 < len && b[idx + 1] == b'r')) && (idx == 0 || !is_ident_char(b[idx - 1])) {
                let mut k = if b[idx] == b'r' { idx + 1 } else { idx + 2 };
                let mut h = 0usize;
                while k < len && b[k] == b'#' {
                    h += 1;
                    k += 1;
                }
                if k < len && b[k] == b'"' {
                    raw_hashes = Some(h);
                    idx = k + 1;
                    continue;
                }
            }
            // Normal string
            if b[idx] == b'"' {
                in_string = true;
                idx += 1;
                continue;
            }
            // Char literal (distinguished from lifetime `'a`)
            if b[idx] == b'\'' {
                if idx + 2 < len && b[idx + 1] == b'\\' {
                    if let Some(close) = b[idx + 2..].iter().position(|&c| c == b'\'') {
                        idx = idx + 2 + close + 1;
                        continue;
                    }
                } else if idx + 2 < len && b[idx + 2] == b'\'' {
                    idx += 3;
                    continue;
                }
                idx += 1;
                continue;
            }
            if b[idx] == b'{' {
                delta += 1;
                saw_open = true;
                idx += 1;
                continue;
            }
            if b[idx] == b'}' {
                delta -= 1;
                if saw_open && delta < min_after_open {
                    min_after_open = delta;
                }
                idx += 1;
                continue;
            }
            idx += 1;
        }
        if !saw_open {
            min_after_open = delta;
        }
        out.push((min_after_open, delta, saw_open));
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_cfg_test_attr(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    compact.starts_with("#[cfg(test)]") || compact.starts_with("#[cfg(all(test,") || compact.starts_with("#[cfg(all(") && compact.contains(",test")
}

fn is_test_attr(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "#[test]" || compact.starts_with("#[test]") {
        return true;
    }
    if compact.starts_with("#[") && (compact.contains("::test]") || compact.contains("::test(")) {
        return true;
    }
    compact.starts_with("#[cfg_attr(") && compact.ends_with(",test)]")
}

fn extract_fn_name(trimmed: &str) -> Option<String> {
    if trimmed.starts_with("//") || trimmed.starts_with('#') {
        return None;
    }
    let idx = trimmed.find("fn ")?;
    if idx > 0 {
        let prev = trimmed.as_bytes()[idx - 1];
        if is_ident_char(prev) {
            return None;
        }
    }
    let rest = trimmed[idx + 3..].trim_start();
    let end = rest.bytes().position(|b| !is_ident_char(b)).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_string())
}

#[derive(Debug)]
struct DiffHunk {
    header: String,
    lines: Vec<String>,
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
}

#[derive(Debug)]
struct FileDiff {
    path: String,
    header_lines: Vec<String>,
    hunks: Vec<DiffHunk>,
    is_new_file: bool,
    is_deleted: bool,
}

fn git_show_file(repo: &Path, rev: &str, rel_path: &str) -> Option<String> {
    let out = Command::new("git").current_dir(repo).env("GIT_TERMINAL_PROMPT", "0").args(["show", &format!("{rev}:{rel_path}")]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn parse_unified_diff(raw: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let b_path = rest.rsplit(" b/").next().unwrap_or("").to_string();
            files.push(FileDiff { path: b_path, header_lines: vec![line.to_string()], hunks: Vec::new(), is_new_file: false, is_deleted: false });
            continue;
        }
        let Some(f) = files.last_mut() else {
            continue;
        };
        if line.starts_with("@@ ") {
            let (old_start, old_count, new_start, new_count) = parse_hunk_ranges(line);
            f.hunks.push(DiffHunk { header: line.to_string(), lines: Vec::new(), old_start, old_count, new_start, new_count });
        } else if let Some(h) = f.hunks.last_mut() {
            h.lines.push(line.to_string());
        } else {
            if line.starts_with("new file mode ") {
                f.is_new_file = true;
            } else if line.starts_with("deleted file mode ") {
                f.is_deleted = true;
            } else if let Some(p) = line.strip_prefix("+++ b/") {
                f.path = p.to_string();
            }
            f.header_lines.push(line.to_string());
        }
    }
    files
}

fn parse_range_token(tok: &str) -> (usize, usize) {
    if let Some((s, c)) = tok.split_once(',') { (s.parse().unwrap_or(1), c.parse().unwrap_or(0)) } else { (tok.parse().unwrap_or(1), 1) }
}

fn parse_hunk_ranges(header: &str) -> (usize, usize, usize, usize) {
    let mut old = (1, 0);
    let mut new = (1, 0);
    let inner = header.strip_prefix("@@ ").and_then(|s| s.split(" @@").next()).unwrap_or("");
    for tok in inner.split_whitespace() {
        if let Some(rest) = tok.strip_prefix('-') {
            old = parse_range_token(rest);
        } else if let Some(rest) = tok.strip_prefix('+') {
            new = parse_range_token(rest);
        }
    }
    (old.0, old.1, new.0, new.1)
}

fn hunk_old_and_new_lines(h: &DiffHunk) -> (Vec<usize>, Vec<usize>) {
    let mut old_lines = Vec::new();
    let mut new_lines = Vec::new();
    let mut cur_old = h.old_start;
    let mut cur_new = h.new_start;
    for l in &h.lines {
        if l.starts_with('+') && !l.starts_with("+++") {
            new_lines.push(cur_new);
            cur_new += 1;
        } else if l.starts_with('-') && !l.starts_with("---") {
            old_lines.push(cur_old);
            cur_old += 1;
        } else if l.starts_with(' ') {
            cur_old += 1;
            cur_new += 1;
        }
    }
    if old_lines.is_empty() && h.old_count > 0 {
        old_lines.push(h.old_start.max(1));
    }
    if new_lines.is_empty() && h.new_count > 0 {
        new_lines.push(h.new_start.max(1));
    }
    (old_lines, new_lines)
}

/// Find the nearest enclosing directory containing `Cargo.toml` for `rel_path`
/// inside `head` (checked via `git show head:<dir>/Cargo.toml`). Returns an
/// empty `PathBuf` for the repository root.
fn find_manifest_dir(repo: &Path, rev: &str, rel_path: &str) -> PathBuf {
    let mut cur = Path::new(rel_path).parent();
    while let Some(dir) = cur {
        let candidate = if dir.as_os_str().is_empty() { "Cargo.toml".to_string() } else { format!("{}/Cargo.toml", dir.to_string_lossy().replace('\\', "/")) };
        if git_show_file(repo, rev, &candidate).is_some() {
            return dir.to_path_buf();
        }
        cur = dir.parent();
    }
    PathBuf::new()
}

/// Split `git diff base..head` cleanly into `test_patch`, affected test names,
/// doctests flag, touched code/test files, and per-manifest targets.
pub fn split_diff(repo: &Path, base: &str, head: &str) -> Result<SplitResult, String> {
    let out = Command::new("git")
        .current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.quotepath=false", "diff", "--no-color", "-U1", "--no-renames", base, head])
        .output()
        .map_err(|e| format!("spawn git diff: {e}"))?;
    if !out.status.success() {
        return Err(format!("git diff {base}..{head} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let file_diffs = parse_unified_diff(&raw);

    let mut test_patch = String::new();
    let mut integration_test_patch = String::new();
    let mut code_files = BTreeSet::new();
    let mut test_files = BTreeSet::new();
    let mut per_manifest: BTreeMap<PathBuf, (BTreeSet<String>, bool)> = BTreeMap::new();
    let mut int_per_manifest: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    let mut added_code_lines: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut code_manifest_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut py_test_files: BTreeSet<String> = BTreeSet::new();
    let mut verifier_files: BTreeSet<String> = BTreeSet::new();

    for fd in file_diffs {
        if is_python_test_file(&fd.path) {
            test_files.insert(fd.path.clone());
            if !fd.is_deleted {
                py_test_files.insert(fd.path.clone());
            }
            append_file_patch(&mut test_patch, &fd.header_lines, &fd.hunks);
            append_file_patch(&mut integration_test_patch, &fd.header_lines, &fd.hunks);
            continue;
        }
        if is_python_code_file(&fd.path) || (!is_rust_file(&fd.path) && is_gate_or_verifier_code(&fd.path)) {
            code_files.insert(fd.path.clone());
            if is_gate_or_verifier_code(&fd.path) {
                verifier_files.insert(fd.path.clone());
            }
            continue;
        }
        if !is_rust_file(&fd.path) {
            continue;
        }

        let inspect_rev = if fd.is_deleted { base } else { head };
        let head_src = if fd.is_deleted { None } else { git_show_file(repo, head, &fd.path) };
        let inspect_src = if fd.is_deleted { git_show_file(repo, base, &fd.path) } else { head_src.clone() };
        let head_map = head_src.as_deref().map(analyze_rust_file).unwrap_or_default();
        let manifest_dir = find_manifest_dir(repo, head, &fd.path);

        if is_whole_test_rust_file(repo, inspect_rev, &fd.path, inspect_src.as_deref()) {
            let is_integration = is_cargo_test_target(&fd.path);
            test_files.insert(fd.path.clone());
            append_file_patch(&mut test_patch, &fd.header_lines, &fd.hunks);
            if is_integration {
                append_file_patch(&mut integration_test_patch, &fd.header_lines, &fd.hunks);
            }
            let entry = per_manifest.entry(manifest_dir.clone()).or_default();
            for h in &fd.hunks {
                let (_old_lns, new_lns) = hunk_old_and_new_lines(h);
                for ln in new_lns {
                    if let Some(Some(name)) = head_map.test_fn_by_line.get(ln) {
                        entry.0.insert(name.clone());
                        if is_integration {
                            int_per_manifest.entry(manifest_dir.clone()).or_default().insert(name.clone());
                        }
                    }
                }
            }
            if fd.is_new_file {
                for name in head_map.test_fn_by_line.iter().flatten() {
                    entry.0.insert(name.clone());
                    if is_integration {
                        int_per_manifest.entry(manifest_dir.clone()).or_default().insert(name.clone());
                    }
                }
            }
            continue;
        }

        // Mixed `src/**` file: classify `-` lines against BASE and `+` lines against HEAD!
        let base_map = if fd.is_new_file { None } else { git_show_file(repo, base, &fd.path) }.as_deref().map(analyze_rust_file).unwrap_or_default();
        let mut test_hunks: Vec<&DiffHunk> = Vec::new();
        let mut has_code_hunk = false;

        for h in &fd.hunks {
            let (old_lns, new_lns) = hunk_old_and_new_lines(h);
            let touches_test_or_doctest = old_lns.iter().any(|ln| base_map.test_lines.contains(ln) || base_map.doctest_lines.contains(ln))
                || new_lns.iter().any(|ln| head_map.test_lines.contains(ln) || head_map.doctest_lines.contains(ln));
            let all_non_prod = (!old_lns.is_empty() || !new_lns.is_empty())
                && old_lns.iter().all(|ln| base_map.is_non_prod(*ln))
                && new_lns.iter().all(|ln| head_map.is_non_prod(*ln));
            let test_only = touches_test_or_doctest && all_non_prod;

            for ln in &new_lns {
                if head_map.doctest_lines.contains(ln) {
                    per_manifest.entry(manifest_dir.clone()).or_default().1 = true;
                }
                if let Some(Some(name)) = head_map.test_fn_by_line.get(*ln) {
                    per_manifest.entry(manifest_dir.clone()).or_default().0.insert(name.clone());
                }
                if !test_only && !head_map.is_non_prod(*ln) {
                    added_code_lines.entry(fd.path.clone()).or_default().insert(*ln);
                }
            }
            if test_only {
                test_hunks.push(h);
                if old_lns.iter().any(|ln| base_map.doctest_lines.contains(ln)) {
                    per_manifest.entry(manifest_dir.clone()).or_default().1 = true;
                }
            } else {
                has_code_hunk = true;
            }
        }

        if !test_hunks.is_empty() {
            test_files.insert(fd.path.clone());
            append_file_patch(&mut test_patch, &fd.header_lines, test_hunks);
        }
        if has_code_hunk {
            code_files.insert(fd.path.clone());
            code_manifest_dirs.insert(manifest_dir);
            if is_gate_or_verifier_code(&fd.path) {
                verifier_files.insert(fd.path.clone());
            }
        }
    }

    let mut affected_set = BTreeSet::new();
    let mut doctests_touched = false;
    let manifest_targets = per_manifest
        .into_iter()
        .filter(|(_, (tests, doc))| !tests.is_empty() || *doc)
        .map(|(dir, (tests, doctests))| {
            affected_set.extend(tests.iter().cloned());
            doctests_touched |= doctests;
            (dir, ManifestTarget { tests: tests.into_iter().collect(), doctests })
        })
        .collect();

    let integration_manifest_targets = int_per_manifest
        .into_iter()
        .filter(|(_, tests)| !tests.is_empty())
        .map(|(dir, tests)| (dir, ManifestTarget { tests: tests.into_iter().collect(), doctests: false }))
        .collect();

    Ok(SplitResult {
        test_patch,
        affected_tests: affected_set.into_iter().collect(),
        doctests_touched,
        code_files: code_files.into_iter().collect(),
        test_files: test_files.into_iter().collect(),
        manifest_targets,
        added_code_lines,
        code_manifest_dirs,
        py_test_files: py_test_files.into_iter().collect(),
        integration_test_patch,
        integration_manifest_targets,
        verifier_files: verifier_files.into_iter().collect(),
    })
}

fn append_file_patch<'a>(dst: &mut String, headers: &[String], hunks: impl IntoIterator<Item = &'a DiffHunk>) {
    for h in headers {
        dst.push_str(h);
        dst.push('\n');
    }
    for hunk in hunks {
        dst.push_str(&hunk.header);
        dst.push('\n');
        for l in &hunk.lines {
            dst.push_str(l);
            dst.push('\n');
        }
    }
}
