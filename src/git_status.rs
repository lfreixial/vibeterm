//! Optional status lookup. Keep repository work off both the renderer and PTY threads.
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
};

pub fn lookup(dir: &Path) -> Option<String> {
    let mut child = Command::new("timeout")
        .args([
            "--kill-after=1s",
            "2s",
            "git",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "--branch",
            "--ignore-submodules=all",
        ])
        .current_dir(dir)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    let result = child.stdout.take()?.take(4096).read_to_end(&mut bytes);
    let success = child.wait().ok()?.success();
    result.ok()?;
    if !success && bytes.len() < 4096 {
        return None;
    }
    summary(&String::from_utf8_lossy(&bytes))
}

fn summary(output: &str) -> Option<String> {
    let (head, rest) = output.strip_prefix("## ")?.split_once('\n')?;
    let branch = head
        .split("...")
        .next()?
        .trim_start_matches("No commits yet on ");
    if branch.is_empty() || branch.chars().any(char::is_control) {
        return None;
    }
    let label: String = branch.chars().take(48).collect();
    Some(format!(
        "Git {label}{}",
        if rest.is_empty() { "" } else { " *" }
    ))
}

#[test]
fn status_summarizes_branch_without_filenames() {
    assert_eq!(
        summary("## main...origin/main [ahead 1]\n").as_deref(),
        Some("Git main")
    );
    assert_eq!(
        summary("## feat/test\n?? private\n").as_deref(),
        Some("Git feat/test *")
    );
    assert_eq!(summary("fatal: not a repository"), None);
}
