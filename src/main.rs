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

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();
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

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let next_val = |idx: &mut usize, flag: &str| -> Result<String, String> {
            *idx += 1;
            args.get(*idx).cloned().ok_or_else(|| format!("{flag} requires a value"))
        };
        match a {
            "-h" | "--help" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("cargo-causal {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--base" => match next_val(&mut i, "--base") {
                Ok(v) => base = v,
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--head" => match next_val(&mut i, "--head") {
                Ok(v) => head = v,
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--repo" => match next_val(&mut i, "--repo") {
                Ok(v) => repo_arg = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--mode" => match next_val(&mut i, "--mode") {
                Ok(v) => mode_arg = v,
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--runner" => match next_val(&mut i, "--runner") {
                Ok(v) => runner_arg = v,
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--target-dir" => match next_val(&mut i, "--target-dir") {
                Ok(v) => target_dir_arg = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--timeout" => match next_val(&mut i, "--timeout").and_then(|v| v.parse::<u64>().map_err(|e| format!("invalid --timeout: {e}"))) {
                Ok(v) => timeout_secs = v.max(1),
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--locked" => locked = true,
            "--coverage" => coverage = true,
            "--lcov-file" => match next_val(&mut i, "--lcov-file") {
                Ok(v) => lcov_file = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--json" => json_out = true,
            "--summary-file" => match next_val(&mut i, "--summary-file") {
                Ok(v) => summary_file = Some(PathBuf::from(v)),
                Err(e) => {
                    eprintln!("cargo-causal: {e}");
                    return ExitCode::from(2);
                }
            },
            "--github-step-summary" => github_step_summary = true,
            other => {
                eprintln!("cargo-causal: unknown argument {other:?}\n\n{}", usage());
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let start_dir = repo_arg.unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let repo = match git_toplevel(&start_dir) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cargo-causal: {e}");
            return ExitCode::from(2);
        }
    };
    let mode = if mode_arg == "auto" {
        None
    } else {
        match Mode::parse(&mode_arg) {
            Ok(m) => Some(m),
            Err(e) => {
                eprintln!("cargo-causal: {e}");
                return ExitCode::from(2);
            }
        }
    };
    let runner = match RunnerKind::detect(&runner_arg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cargo-causal: {e}");
            return ExitCode::from(2);
        }
    };
    let target_dir = target_dir_arg.unwrap_or_else(|| repo.join("target").join("causal"));

    let cfg = CheckConfig { repo, base, head, mode, runner, target_dir, locked, timeout: Duration::from_secs(timeout_secs), coverage, lcov_file };

    match run_causal_check(&cfg) {
        Ok(verdict) => {
            if json_out {
                print!("{}", verdict.to_json());
            } else {
                println!("{}", verdict.to_human_string());
            }
            let summary_dest = summary_file
                .or_else(|| if github_step_summary { env::var_os("GITHUB_STEP_SUMMARY").filter(|v| !v.is_empty()).map(PathBuf::from) } else { None });
            if let Some(path) = summary_dest {
                if let Err(e) = OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| writeln!(f, "{}", verdict.to_markdown())) {
                    eprintln!("cargo-causal: failed to write summary to {}: {e}", path.display());
                    return ExitCode::from(2);
                }
            }
            if verdict.ok { ExitCode::SUCCESS } else { ExitCode::from(1) }
        }
        Err(e) => {
            eprintln!("cargo-causal: error: {e}");
            ExitCode::from(2)
        }
    }
}
