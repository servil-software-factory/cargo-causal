//! CLI entrypoint for `cargo causal` / `cargo-causal`.

use cargo_causal::selector::RunnerKind;
use cargo_causal::verdict::Mode;
use cargo_causal::{CheckConfig, run_causal_check};
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

fn usage() -> &'static str {
    "cargo-causal — Deterministic RED->GREEN Causal Testing for Rust/Cargo

USAGE:
    cargo causal [OPTIONS]
    cargo-causal [OPTIONS]

OPTIONS:
    --base <REV>           Base revision (default: HEAD~1)
    --head <REV>           Head revision (default: HEAD)
    --repo <PATH>          Path to Git repository (default: current git toplevel)
    --mode <MODE>          auto | fix | api | perf | refactor (default: auto from Causal-Mode trailer)
    --runner <RUNNER>      auto | nextest | cargo (default: auto)
    --target-dir <PATH>    Shared Cargo target directory (default: <repo>/target/causal)
    --timeout <SECS>       Per-run timeout in seconds (default: 300)
    --locked               Pass --locked to cargo test / cargo nextest
    --coverage             Verify every added/modified executable code line executed (via cargo llvm-cov --lcov)
    --lcov-file <PATH>     Verify diff line coverage against an existing LCOV file (no cargo-llvm-cov needed)
    --json                 Emit machine-readable JSON verdict
    --summary-file <PATH>  Append Markdown summary table to <PATH>
    --github-step-summary  Append Markdown summary table to $GITHUB_STEP_SUMMARY (if set)
    -h, --help             Show this help text
    -V, --version          Show version"
}

fn git_toplevel(dir: &PathBuf) -> Result<PathBuf, String> {
    let out =
        Command::new("git").current_dir(dir).args(["rev-parse", "--show-toplevel"]).output().map_err(|e| format!("git rev-parse --show-toplevel: {e}"))?;
    if !out.status.success() {
        return Err(format!("not inside a Git repository: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

fn run_cli(mut args: Vec<String>) -> Result<ExitCode, String> {
    // When invoked as `cargo causal ...`, Cargo passes `"causal"` as argv[1].
    if args.first().map(String::as_str) == Some("causal") {
        args.remove(0);
    }

    let mut base = "HEAD~1".to_string();
    let mut head = "HEAD".to_string();
    let mut repo_arg: Option<PathBuf> = None;
    let mut mode_arg = "auto".to_string();
    let mut runner_arg = "auto".to_string();
    let mut target_dir_arg: Option<PathBuf> = None;
    let mut timeout_secs: u64 = 300;
    let mut locked = false;
    let mut coverage = false;
    let mut lcov_file: Option<PathBuf> = None;
    let mut json_out = false;
    let mut summary_file: Option<PathBuf> = None;
    let mut github_step_summary = false;

    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let mut val = |flag: &str| it.next().ok_or_else(|| format!("{flag} requires a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                return Ok(ExitCode::SUCCESS);
            }
            "-V" | "--version" => {
                println!("cargo-causal {} ({})", env!("CARGO_PKG_VERSION"), env!("CARGO_CAUSAL_GIT_SHA"));
                return Ok(ExitCode::SUCCESS);
            }
            "--base" => base = val("--base")?,
            "--head" => head = val("--head")?,
            "--repo" => repo_arg = Some(PathBuf::from(val("--repo")?)),
            "--mode" => mode_arg = val("--mode")?,
            "--runner" => runner_arg = val("--runner")?,
            "--target-dir" => target_dir_arg = Some(PathBuf::from(val("--target-dir")?)),
            "--timeout" => {
                let raw = val("--timeout")?;
                timeout_secs = raw.parse::<u64>().map_err(|e| format!("invalid --timeout: {e}"))?.max(1);
            }
            "--locked" => locked = true,
            "--coverage" => coverage = true,
            "--lcov-file" => lcov_file = Some(PathBuf::from(val("--lcov-file")?)),
            "--json" => json_out = true,
            "--summary-file" => summary_file = Some(PathBuf::from(val("--summary-file")?)),
            "--github-step-summary" => github_step_summary = true,
            other => return Err(format!("unknown argument {other:?}\n\n{}", usage())),
        }
    }

    let start_dir = repo_arg.unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let repo = git_toplevel(&start_dir)?;
    let mode = if mode_arg == "auto" { None } else { Some(Mode::parse(&mode_arg)?) };
    let runner = RunnerKind::detect(&runner_arg)?;
    let target_dir = target_dir_arg.unwrap_or_else(|| repo.join("target").join("causal"));
    let cfg = CheckConfig { repo, base, head, mode, runner, target_dir, locked, timeout: Duration::from_secs(timeout_secs), coverage, lcov_file };

    let verdict = run_causal_check(&cfg).map_err(|e| format!("error: {e}"))?;
    if json_out {
        print!("{}", verdict.to_json());
    } else {
        println!("{}", verdict.to_human_string());
    }
    let summary_dest =
        summary_file.or_else(|| if github_step_summary { env::var_os("GITHUB_STEP_SUMMARY").filter(|v| !v.is_empty()).map(PathBuf::from) } else { None });
    if let Some(path) = summary_dest {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "{}", verdict.to_markdown()))
            .map_err(|e| format!("failed to write summary to {}: {e}", path.display()))?;
    }
    Ok(if verdict.ok { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

fn main() -> ExitCode {
    match run_cli(env::args().skip(1).collect()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("cargo-causal: {e}");
            ExitCode::from(2)
        }
    }
}
