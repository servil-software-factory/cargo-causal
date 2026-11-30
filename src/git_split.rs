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
}

/// Returns true if `rel_path` is a whole test file by path convention.
pub fn is_whole_test_file(rel_path: &str) -> bool {
    if !rel_path.ends_with(".rs") {
        return false;
    }
    rel_path.starts_with("tests/")
        || rel_path.contains("/tests/")
        || rel_path.starts_with("benches/")
        || rel_path.contains("/benches/")
        || rel_path.ends_with("_test.rs")
        || rel_path.ends_with("_tests.rs")
}

/// Returns true if `rel_path` is a Rust source file.
pub fn is_rust_file(rel_path: &str) -> bool {
    rel_path.ends_with(".rs")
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
    /// Map from 1-indexed line number to enclosing `#[test]` function name (if any).
    pub test_fn_by_line: Vec<Option<String>>,
}

/// Scan a Rust file with string/char/raw-string/comment-aware brace tracking
/// to find all `#[cfg(test)]` items, `#[test]` functions, and doctest fences.
pub fn analyze_rust_file(src: &str) -> RustLineMap {
    let lines: Vec<&str> = src.lines().collect();
    let n = lines.len();
    let mut map =
        RustLineMap { test_lines: HashSet::new(), doc_comment_lines: HashSet::new(), doctest_lines: HashSet::new(), test_fn_by_line: vec![None; n + 1] };

    // Pass 1: Detect doc-comment lines and doc-comment code fences (`///` or `//!`).
    let mut in_doc_fence = false;
    for (idx, line) in lines.iter().enumerate() {
        let ln = idx + 1;
        let trimmed = line.trim_start();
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
            let start_line = i; // 0-indexed
            let start_depth = depth;
            // Walk forward through stacked attributes & signature to find either `{ ... }` or `;`.
            let mut j = i;
            let mut cur_depth = depth;
            let mut saw_open_brace = false;
            let mut fn_name: Option<String> = None;
            let mut mark_test_fn = is_test;

            while j < n {
                let lt = lines[j].trim();
                // Inspect item attributes & signature ONLY before the opening `{` so nested
                // helper `fn`s or `#[test]` items inside a `#[cfg(test)] mod` are NOT attributed
                // to the outer `mod` span (index_nested_test_fns handles nested `#[test]`s).
                if !saw_open_brace {
                    if is_test_attr(lt) {
                        mark_test_fn = true;
                    }
                    if fn_name.is_none()
                        && let Some(name) = extract_fn_name(lt)
                    {
                        fn_name = Some(name);
                    }
                }
                let (min_after_open, delta, had_open) = line_deltas[j];
                if had_open {
                    saw_open_brace = true;
                }
                let next_depth = cur_depth + delta;
                if saw_open_brace && next_depth <= start_depth && min_after_open <= start_depth {
                    cur_depth = next_depth;
                    j += 1;
                    break;
                }
                if !saw_open_brace && lt.ends_with(';') && !lt.starts_with('#') && !lt.starts_with("//") {
                    cur_depth = next_depth;
                    j += 1;
                    break;
                }
                cur_depth = next_depth;
                j += 1;
            }

            for k in start_line..j {
                map.test_lines.insert(k + 1);
                if mark_test_fn && let Some(ref name) = fn_name {
                    map.test_fn_by_line[k + 1] = Some(name.clone());
                }
            }

            // If this was a `#[cfg(test)] mod ...` block (not a single `#[test] fn`),
            // index individual `#[test] fn` items inside it accurately!
            if is_cfg_test && !mark_test_fn {
                index_nested_test_fns(&lines, &line_deltas, start_line, j, &mut map.test_fn_by_line);
            }

            depth = cur_depth;
            i = j;
            continue;
        }
        depth += line_deltas[i].1;
        i += 1;
    }

    map
}

fn index_nested_test_fns(lines: &[&str], deltas: &[(i32, i32, bool)], start: usize, end: usize, out: &mut [Option<String>]) {
    let mut i = start;
    let mut depth = 0i32;
    while i < end {
        let trimmed = lines[i].trim();
        if is_test_attr(trimmed) {
            let fn_start = i;
            let base_depth = depth;
            let mut j = i;
            let mut cur_depth = depth;
            let mut saw_open = false;
            let mut fn_name = None;
            while j < end {
                let lt = lines[j].trim();
                if !saw_open
                    && fn_name.is_none()
                    && let Some(name) = extract_fn_name(lt)
                {
                    fn_name = Some(name);
                }
                let (min_d, delta, had_open) = deltas[j];
                if had_open {
                    saw_open = true;
                }
                let next_d = cur_depth + delta;
                if saw_open && next_d <= base_depth && min_d <= base_depth {
                    cur_depth = next_d;
                    j += 1;
                    break;
                }
                cur_depth = next_d;
                j += 1;
            }
            if let Some(name) = fn_name {
                for k in fn_start..j {
                    out[k + 1] = Some(name.clone());
                }
            }
            depth = cur_depth;
            i = j;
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
    let mut files = Vec::new();
    let mut cur_file: Option<FileDiff> = None;
    let mut cur_hunk: Option<DiffHunk> = None;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(mut f) = cur_file.take() {
                if let Some(h) = cur_hunk.take() {
                    f.hunks.push(h);
                }
                files.push(f);
            }
            let b_path = rest.rsplit(" b/").next().unwrap_or("").to_string();
            cur_file = Some(FileDiff { path: b_path, header_lines: vec![line.to_string()], hunks: Vec::new(), is_new_file: false, is_deleted: false });
            continue;
        }

        let Some(ref mut f) = cur_file else {
            continue;
        };

        if line.starts_with("@@ ") {
            if let Some(h) = cur_hunk.take() {
                f.hunks.push(h);
            }
            let (old_start, old_count, new_start, new_count) = parse_hunk_ranges(line);
            cur_hunk = Some(DiffHunk { header: line.to_string(), lines: Vec::new(), old_start, old_count, new_start, new_count });
        } else if let Some(ref mut h) = cur_hunk {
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

    if let Some(mut f) = cur_file.take() {
        if let Some(h) = cur_hunk.take() {
            f.hunks.push(h);
        }
        files.push(f);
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
    let mut affected_set = BTreeSet::new();
    let mut code_files = BTreeSet::new();
    let mut test_files = BTreeSet::new();
    let mut doctests_touched = false;
    let mut per_manifest: BTreeMap<PathBuf, (BTreeSet<String>, bool)> = BTreeMap::new();
    let mut added_code_lines: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut code_manifest_dirs: BTreeSet<PathBuf> = BTreeSet::new();

    for fd in file_diffs {
        if !is_rust_file(&fd.path) {
            continue;
        }

        let base_src = if fd.is_new_file { None } else { git_show_file(repo, base, &fd.path) };
        let head_src = if fd.is_deleted { None } else { git_show_file(repo, head, &fd.path) };
        let base_map = base_src.as_deref().map(analyze_rust_file).unwrap_or_default();
        let head_map = head_src.as_deref().map(analyze_rust_file).unwrap_or_default();
        let manifest_dir = find_manifest_dir(repo, head, &fd.path);

        if is_whole_test_file(&fd.path) {
            test_files.insert(fd.path.clone());
            append_file_patch(&mut test_patch, &fd.header_lines, &fd.hunks);
            let entry = per_manifest.entry(manifest_dir).or_default();
            for h in &fd.hunks {
                let (_old_lns, new_lns) = hunk_old_and_new_lines(h);
                for ln in new_lns {
                    if let Some(Some(name)) = head_map.test_fn_by_line.get(ln) {
                        affected_set.insert(name.clone());
                        entry.0.insert(name.clone());
                    }
                }
            }
            if fd.is_new_file {
                for name in head_map.test_fn_by_line.iter().flatten() {
                    affected_set.insert(name.clone());
                    entry.0.insert(name.clone());
                }
            }
            continue;
        }

        // Mixed `src/**` file: classify `-` lines against BASE and `+` lines against HEAD!
        let mut test_hunks: Vec<&DiffHunk> = Vec::new();
        let mut has_code_hunk = false;

        let line_is_non_prod = |ln: usize, map: &RustLineMap, src: &Option<String>| {
            map.test_lines.contains(&ln)
                || map.doc_comment_lines.contains(&ln)
                || src.as_deref().and_then(|s| s.lines().nth(ln.saturating_sub(1))).is_some_and(|l| l.trim().is_empty())
        };

        for h in &fd.hunks {
            let (old_lns, new_lns) = hunk_old_and_new_lines(h);
            let touches_test_or_doctest = old_lns.iter().any(|ln| base_map.test_lines.contains(ln) || base_map.doctest_lines.contains(ln))
                || new_lns.iter().any(|ln| head_map.test_lines.contains(ln) || head_map.doctest_lines.contains(ln));
            let all_non_prod = (!old_lns.is_empty() || !new_lns.is_empty())
                && old_lns.iter().all(|ln| line_is_non_prod(*ln, &base_map, &base_src))
                && new_lns.iter().all(|ln| line_is_non_prod(*ln, &head_map, &head_src));

            if touches_test_or_doctest && all_non_prod {
                test_hunks.push(h);
                let entry = per_manifest.entry(manifest_dir.clone()).or_default();
                for ln in &new_lns {
                    if head_map.doctest_lines.contains(ln) {
                        doctests_touched = true;
                        entry.1 = true;
                    }
                    if let Some(Some(name)) = head_map.test_fn_by_line.get(*ln) {
                        affected_set.insert(name.clone());
                        entry.0.insert(name.clone());
                    }
                }
                for ln in &old_lns {
                    if base_map.doctest_lines.contains(ln) {
                        doctests_touched = true;
                        entry.1 = true;
                    }
                }
            } else {
                has_code_hunk = true;
                for ln in &new_lns {
                    if head_map.doctest_lines.contains(ln) {
                        doctests_touched = true;
                        per_manifest.entry(manifest_dir.clone()).or_default().1 = true;
                    }
                    if let Some(Some(name)) = head_map.test_fn_by_line.get(*ln) {
                        affected_set.insert(name.clone());
                        per_manifest.entry(manifest_dir.clone()).or_default().0.insert(name.clone());
                    }
                    if !line_is_non_prod(*ln, &head_map, &head_src) {
                        added_code_lines.entry(fd.path.clone()).or_default().insert(*ln);
                    }
                }
            }
        }

        if !test_hunks.is_empty() {
            test_files.insert(fd.path.clone());
            append_file_patch_refs(&mut test_patch, &fd.header_lines, &test_hunks);
        }
        if has_code_hunk {
            code_files.insert(fd.path.clone());
            code_manifest_dirs.insert(manifest_dir);
        }
    }

    let manifest_targets = per_manifest
        .into_iter()
        .filter(|(_, (tests, doc))| !tests.is_empty() || *doc)
        .map(|(dir, (tests, doctests))| (dir, ManifestTarget { tests: tests.into_iter().collect(), doctests }))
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
    })
}

fn append_file_patch(dst: &mut String, headers: &[String], hunks: &[DiffHunk]) {
    let refs: Vec<&DiffHunk> = hunks.iter().collect();
    append_file_patch_refs(dst, headers, &refs);
}

fn append_file_patch_refs(dst: &mut String, headers: &[String], hunks: &[&DiffHunk]) {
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
