//! Other targets (not Linux, macOS or Windows): there is no confinement, so the model's shell never runs. Same functions as `sandbox.rs`.

use std::io;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub const MODE: &str = "none";

pub fn wrap(_: &[String], _: &Path) -> io::Result<Command> {
    Err(io::Error::other(refusal()))
}

/// Kills what a check started: its process group on Unix.
pub struct Tree(u32);

impl Tree {
    pub fn kill(&self) {
        bribey_providers::kill_tree(self.0);
    }
}

pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    let child = command.spawn()?;
    let tree = Tree(child.id());
    Ok((child, tree))
}

pub fn supported() -> bool {
    false
}

pub fn confine(_: &mut Command, _: &Path) -> io::Result<()> {
    Err(io::Error::other(refusal()))
}

pub struct ShellOutput {
    pub code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
    pub dropped: usize,
}

pub fn run(_: &[String], _: &Path, _: Duration, _: &AtomicBool) -> Result<ShellOutput, String> {
    Err(refusal())
}

pub(crate) fn refusal() -> String {
    format!("no OS sandbox is available on {} (needs Linux, macOS or Windows); shell commands do not run", std::env::consts::OS)
}

pub(crate) fn run_guarded(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool, _: bool) -> Result<ShellOutput, String> {
    run(argv, root, timeout, cancel)
}
