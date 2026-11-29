//! RAII isolated detached Git worktrees for zero-dirt counterfactual execution.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Isolated temporary directory holding scratch detached worktrees.
/// Dropping removes every registered worktree via `git worktree remove --force`
/// and deletes the scratch directory unconditionally.
pub struct ScratchWorktrees {
    repo: PathBuf,
    root: PathBuf,
    worktrees: Vec<PathBuf>,
}

impl ScratchWorktrees {
    pub fn new(repo: &Path) -> Result<Self, String> {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("cargo-causal-{}-{seq}", std::process::id()));
        if root.exists() {
            let _ = fs::remove_dir_all(&root);
        }
        fs::create_dir_all(&root).map_err(|e| format!("create temp dir {}: {e}", root.display()))?;
        Ok(Self { repo: repo.to_path_buf(), root, worktrees: Vec::new() })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Create a detached worktree at `rev` inside this scratch directory.
    pub fn add(&mut self, label: &str, rev: &str) -> Result<PathBuf, String> {
        let wt = self.root.join(label);
        let out = Command::new("git")
            .current_dir(&self.repo)
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["worktree", "add", "--detach", "--quiet"])
            .arg(&wt)
            .arg(rev)
            .output()
            .map_err(|e| format!("spawn git worktree add: {e}"))?;
        if !out.status.success() {
            return Err(format!("git worktree add {rev} failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        self.worktrees.push(wt.clone());
        Ok(wt)
    }
}

impl Drop for ScratchWorktrees {
    fn drop(&mut self) {
        for wt in &self.worktrees {
            let _ = Command::new("git").current_dir(&self.repo).env("GIT_TERMINAL_PROMPT", "0").args(["worktree", "remove", "--force"]).arg(wt).output();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
