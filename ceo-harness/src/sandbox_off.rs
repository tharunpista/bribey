//! Non-Linux targets: there is no confinement, so the model's shell never runs. Same functions as `sandbox.rs`.

use std::io;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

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
    format!("no OS sandbox is available on {} (needs Linux with Landlock ABI 3+ and seccomp); shell commands do not run", std::env::consts::OS)
}
