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
            "fix" | "bug" | "behavior" => Ok(Self::Fix),
            "api" | "feature" => Ok(Self::Api),
            "perf" => Ok(Self::Perf),
            "refactor" | "docs" | "tools" | "ci" => Ok(Self::Refactor),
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
        let mut fields: Vec<(&str, String)> = vec![
            ("mode", json_escape(self.mode.as_str())),
            ("base", json_escape(&self.base)),
            ("head", json_escape(&self.head)),
            ("runner", json_escape(&self.runner)),
            ("affected_tests", json_str_list(&self.affected_tests)),
            ("doctests_touched", self.doctests_touched.to_string()),
            ("code_files_touched", json_str_list(&self.code_files_touched)),
            ("test_files_touched", json_str_list(&self.test_files_touched)),
            ("base_outcome", json_escape(self.base_outcome.as_str())),
            ("head_outcome", json_escape(self.head_outcome.as_str())),
            ("base_tests_run", self.base_tests_run.to_string()),
            ("head_tests_run", self.head_tests_run.to_string()),
        ];
        if let Some(cov) = &self.coverage {
            fields.push(("coverage_instrumented_lines", cov.instrumented_lines.to_string()));
            fields.push(("coverage_covered_lines", cov.covered_lines.to_string()));
            fields.push(("coverage_uncovered", json_str_list(&cov.uncovered)));
        }
        fields.push(("ok", self.ok.to_string()));
        fields.push(("reason", json_escape(&self.reason)));
        fields.push(("elapsed_s", format!("{:.2}", self.elapsed_secs)));
        let body = fields.into_iter().map(|(k, v)| format!("  {}: {v}", json_escape(k))).collect::<Vec<_>>().join(",\n");
        format!("{{\n{body}\n}}\n")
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

fn json_str_list(items: &[String]) -> String {
    let inner = items.iter().map(|s| json_escape(s)).collect::<Vec<_>>().join(", ");
    format!("[{inner}]")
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
