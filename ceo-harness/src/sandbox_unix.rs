//! The Unix half of `spawn`: the command leads its own process group, and the group is what gets killed.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

pub struct Tree(i32);

impl Tree {
    /// killpg. Only call before the child is reaped or right after: later the id may be reused.
    pub fn kill(&self) {
        // SAFETY: a plain syscall on a group we created; a group already gone returns ESRCH.
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
    let child = command.process_group(0).spawn()?;
    let tree = Tree(child.id() as i32);
    Ok((child, tree))
}
