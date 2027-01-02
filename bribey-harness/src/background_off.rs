//! Non-Linux targets: background jobs need the sandbox, so none can start. Same functions as `background.rs`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub fn start(_: &[String], _: &Path, _: (PathBuf, File), _: &AtomicBool, _: bool) -> Result<usize, String> {
    Err(crate::sandbox::refusal())
}

pub fn output(_: u64, _: &Path) -> Result<(String, String), String> {
    Err(crate::sandbox::refusal())
}

pub fn stop(_: u64, _: &Path) -> Result<String, String> {
    Err(crate::sandbox::refusal())
}
