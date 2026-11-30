//! Commit modes, targeted runner outcomes, and machine-readable verdicts.

use crate::coverage::DiffCoverageReport;
use std::fmt;

/// Honest commit classification per Servil Software Factory Manual Chapter 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Refactor = 0,
    Perf = 1,
    Api = 2,
    Fix = 3,
}

impl Mode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fix" | "behavior" => Ok(Self::Fix),
            "api" => Ok(Self::Api),
            "perf" => Ok(Self::Perf),
            "refactor" | "docs" | "tools" => Ok(Self::Refactor),
            other => Err(format!("invalid mode {other:?} (expected auto, fix, api, perf, or refactor)")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fix => "fix",
            Self::Api => "api",
            Self::Perf => "perf",
            Self::Refactor => "refactor",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Classification of running targeted tests on BASE+test_diff or HEAD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    RuntimeFail,
    CompileError,
    NoTestsMatched,
    InfraError,
    Timeout,
    PatchConflict,
    Skipped,
    SkippedNoTestDiff,
    NotRun,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "PASSED",
            Self::RuntimeFail => "RUNTIME_FAIL",
            Self::CompileError => "COMPILE_ERROR",
            Self::NoTestsMatched => "NO_TESTS_MATCHED",
            Self::InfraError => "INFRA_ERROR",
            Self::Timeout => "TIMEOUT",
            Self::PatchConflict => "PATCH_CONFLICT",
            Self::Skipped => "SKIPPED",
            Self::SkippedNoTestDiff => "SKIPPED_NO_TEST_DIFF",
            Self::NotRun => "NOT_RUN",
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Complete causal verdict for `base..head`.
#[derive(Clone, Debug)]
pub struct Verdict {
    pub mode: Mode,
    pub base: String,
    pub head: String,
    pub runner: String,
    pub affected_tests: Vec<String>,
    pub doctests_touched: bool,
    pub code_files_touched: Vec<String>,
    pub test_files_touched: Vec<String>,
    pub base_outcome: Outcome,
    pub head_outcome: Outcome,
    pub base_tests_run: usize,
    pub head_tests_run: usize,
    pub coverage: Option<DiffCoverageReport>,
    pub ok: bool,
    pub reason: String,
    pub elapsed_secs: f64,
}

impl Verdict {
    /// Format a crisp human/agent-readable summary.
    pub fn to_human_string(&self) -> String {
        let tag = if self.ok { "PASS" } else { "FAIL" };
        let cov_line = match &self.coverage {
            Some(c) if c.uncovered.is_empty() => format!("\n  cov:    {}/{} added executable line(s) covered", c.covered_lines, c.instrumented_lines),
            Some(c) => format!("\n  cov:    {}/{} covered; uncovered: {:?}", c.covered_lines, c.instrumented_lines, c.uncovered),
            None => String::new(),
        };
        format!(
            "cargo-causal [{tag}] mode={} runner={} base={} head={} ({:.2}s)\n  tests:  {:?} (doctests={})\n  files:  code={} test={}{cov_line}\n  detail: {}",
            self.mode,
            self.runner,
            self.base_outcome,
            self.head_outcome,
            self.elapsed_secs,
            self.affected_tests,
            self.doctests_touched,
            self.code_files_touched.len(),
            self.test_files_touched.len(),
            self.reason
        )
    }

    /// Format strict JSON without third-party dependencies.
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("{\n");
        push_kv_str(&mut out, "mode", self.mode.as_str(), true);
        push_kv_str(&mut out, "base", &self.base, true);
        push_kv_str(&mut out, "head", &self.head, true);
        push_kv_str(&mut out, "runner", &self.runner, true);
        push_kv_str_list(&mut out, "affected_tests", &self.affected_tests, true);
        push_kv_bool(&mut out, "doctests_touched", self.doctests_touched, true);
        push_kv_str_list(&mut out, "code_files_touched", &self.code_files_touched, true);
        push_kv_str_list(&mut out, "test_files_touched", &self.test_files_touched, true);
        push_kv_str(&mut out, "base_outcome", self.base_outcome.as_str(), true);
        push_kv_str(&mut out, "head_outcome", self.head_outcome.as_str(), true);
        push_kv_num(&mut out, "base_tests_run", &self.base_tests_run.to_string(), true);
        push_kv_num(&mut out, "head_tests_run", &self.head_tests_run.to_string(), true);
        if let Some(cov) = &self.coverage {
            push_kv_num(&mut out, "coverage_instrumented_lines", &cov.instrumented_lines.to_string(), true);
            push_kv_num(&mut out, "coverage_covered_lines", &cov.covered_lines.to_string(), true);
            push_kv_str_list(&mut out, "coverage_uncovered", &cov.uncovered, true);
        }
        push_kv_bool(&mut out, "ok", self.ok, true);
        push_kv_str(&mut out, "reason", &self.reason, true);
        push_kv_num(&mut out, "elapsed_s", &format!("{:.2}", self.elapsed_secs), false);
        out.push_str("}\n");
        out
    }

    /// Format a compact Markdown table suitable for `$GITHUB_STEP_SUMMARY`.
    pub fn to_markdown(&self) -> String {
        let status = if self.ok { "PASS" } else { "FAIL" };
        let tests = if self.affected_tests.is_empty() {
            "(none)".to_string()
        } else {
            self.affected_tests.iter().map(|t| format!("`{}`", md_escape_cell(t))).collect::<Vec<_>>().join(", ")
        };
        let cov_row = match &self.coverage {
            Some(c) if c.uncovered.is_empty() => format!("| Diff coverage | {}/{} covered |\n", c.covered_lines, c.instrumented_lines),
            Some(c) => {
                let list = c.uncovered.iter().map(|u| format!("`{}`", md_escape_cell(u))).collect::<Vec<_>>().join(", ");
                format!("| Diff coverage | {}/{} covered (uncovered: {list}) |\n", c.covered_lines, c.instrumented_lines)
            }
            None => String::new(),
        };
        format!(
            "### cargo-causal — {status}\n\n\
| Field | Value |\n\
|---|---|\n\
| Mode | `{}` |\n\
| Runner | `{}` |\n\
| Base (`{}`) | `{}` ({} run) |\n\
| Head (`{}`) | `{}` ({} run) |\n\
| Affected tests | {} (doctests: `{}`) |\n\
| Files touched | {} code, {} test |\n\
{cov_row}\
| Elapsed | {:.2}s |\n\
| Detail | {} |\n",
            md_escape_cell(self.mode.as_str()),
            md_escape_cell(&self.runner),
            md_escape_cell(&self.base),
            md_escape_cell(self.base_outcome.as_str()),
            self.base_tests_run,
            md_escape_cell(&self.head),
            md_escape_cell(self.head_outcome.as_str()),
            self.head_tests_run,
            tests,
            self.doctests_touched,
            self.code_files_touched.len(),
            self.test_files_touched.len(),
            self.elapsed_secs,
            md_escape_cell(&self.reason),
        )
    }
}

fn md_escape_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '|' => out.push_str("\\|"),
            '\n' | '\r' => out.push(' '),
            '`' => out.push('\''),
            c => out.push(c),
        }
    }
    out
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn push_kv_str(out: &mut String, k: &str, v: &str, comma: bool) {
    out.push_str("  ");
    out.push_str(&json_escape(k));
    out.push_str(": ");
    out.push_str(&json_escape(v));
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_bool(out: &mut String, k: &str, v: bool, comma: bool) {
    out.push_str("  ");
    out.push_str(&json_escape(k));
    out.push_str(": ");
    out.push_str(if v { "true" } else { "false" });
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_num(out: &mut String, k: &str, v: &str, comma: bool) {
    out.push_str("  ");
    out.push_str(&json_escape(k));
    out.push_str(": ");
    out.push_str(v);
    if comma {
        out.push(',');
    }
    out.push('\n');
}

fn push_kv_str_list(out: &mut String, k: &str, items: &[String], comma: bool) {
    out.push_str("  ");
    out.push_str(&json_escape(k));
    out.push_str(": [");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(&json_escape(item));
    }
    out.push(']');
    if comma {
        out.push(',');
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_summary_escapes_table_delimiters() {
        let v = Verdict {
            mode: Mode::Fix,
            base: "abc123".into(),
            head: "def456".into(),
            runner: "nextest".into(),
            affected_tests: vec!["foo_test".into()],
            doctests_touched: false,
            code_files_touched: vec!["src/lib.rs".into()],
            test_files_touched: vec!["tests/t.rs".into()],
            base_outcome: Outcome::RuntimeFail,
            head_outcome: Outcome::Passed,
            base_tests_run: 1,
            head_tests_run: 1,
            coverage: None,
            ok: true,
            reason: "witness | red\n-> `green`".into(),
            elapsed_secs: 1.25,
        };
        let md = v.to_markdown();
        assert!(md.contains("### cargo-causal — PASS"));
        assert!(md.contains("| Base (`abc123`) | `RUNTIME_FAIL` (1 run) |"));
        assert!(md.contains("| Head (`def456`) | `PASSED` (1 run) |"));
        assert!(md.contains("| Detail | witness \\| red -> 'green' |"));
    }
}
