//! Windows: commands run in an AppContainer (no capabilities, so no network; files only where granted for one run),
//! and every command is also in a Job Object, so cancel, timeout and our own exit kill its whole tree.
//!
//! `supported()` is true only when the startup self-test passes (see `sandbox_windows_selftest.rs`). Without it, only
//! the user's explicit opt-in to host execution runs commands, and nothing is confined.
//! Not confined: the registry, other processes, named pipes, and anything the command reaches through an allowed folder.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME};

pub use super::appcontainer::Child;

pub const MODE: &str = "appcontainer";
pub const NEEDS: &str = "Linux with Landlock, macOS, or Windows with AppContainer (the startup self-test must pass)";

/// The self-test runs once per process; a failure is kept with its reason.
static SELF_TEST: OnceLock<Result<(), String>> = OnceLock::new();

fn self_test() -> &'static Result<(), String> {
    SELF_TEST.get_or_init(super::selftest::run)
}

pub fn supported() -> bool {
    self_test().is_ok()
}

/// Why the self-test failed, for the refusal message; None when it passed or has not run.
pub fn reason() -> Option<String> {
    self_test().as_ref().err().cloned()
}

/// Only builds the request: the command is launched by `spawn`, which is what puts it in the AppContainer.
pub fn wrap(argv: &[String], _root: &Path) -> io::Result<Command> {
    if !supported() {
        return Err(io::Error::other(reason().unwrap_or_else(|| "the AppContainer sandbox is not supported".into())));
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    Ok(command)
}

/// The job holding a command and everything it starts. Dropping it kills them.
pub struct Tree(OwnedHandle);

impl Tree {
    pub fn kill(&self) {
        // SAFETY: the handle is a live job object that we own.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
    }

    /// Puts a suspended process into this job, so no child of it can start outside.
    pub(super) fn adopt(&self, process: HANDLE) -> io::Result<()> {
        // SAFETY: both handles are live.
        match unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), process) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    pub(super) fn new() -> io::Result<Tree> {
        job().map(Tree)
    }
}

pub(super) fn job() -> io::Result<OwnedHandle> {
    // SAFETY: no attributes and no name.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new handle that nothing else owns.
    let job = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: a plain C struct for which all zeroes means no limits.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    // No breakaway flag, so children cannot leave the job.
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the pointer and size describe `limits`, which outlives the call.
    let ok = unsafe {
        SetInformationJobObject(handle, JobObjectExtendedLimitInformation, std::ptr::from_ref(&limits).cast(), size_of_val(&limits) as u32)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Starts the threads of a process created suspended; std does not hand out its main thread.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: a snapshot of all threads; no pointers.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new handle that nothing else owns.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    // SAFETY: a plain C struct; dwSize is set before use.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut resumed = false;
    // SAFETY: the snapshot is live and `entry` is writable.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while more != 0 {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: a thread id from the snapshot.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a new handle that nothing else owns.
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            // SAFETY: a live thread handle with suspend-resume access.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            resumed = true;
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    if resumed {
        Ok(())
    } else {
        Err(io::Error::other("the new process has no thread to resume"))
    }
}

/// Starts the command suspended, puts it in a new job, then lets it run, so no child can start outside the job.
/// With the sandbox supported, the command is a confined request (see `wrap`) and runs in an AppContainer; otherwise
/// it is a host command that only the user's opt-in reaches.
pub fn spawn(command: &mut Command) -> io::Result<(Child, Tree)> {
    if supported() {
        return super::appcontainer::launch(command);
    }
    let job = job()?;
    let mut child = command.creation_flags(CREATE_SUSPENDED).spawn()?;
    // SAFETY: both handles are live.
    let placed = match unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } {
        0 => Err(io::Error::last_os_error()),
        _ => resume(child.id()),
    };
    if let Err(e) = placed {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok((Child::host(child), Tree(job)))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    /// Runs on Windows only. Unit-test builds start with host execution allowed.
    #[test]
    fn a_timeout_kills_the_grandchild_too() {
        let work = std::env::temp_dir().join(format!("ceo-job-{}", std::process::id()));
        // The command runs in its working folder (readable, not writable), so the marks go to the run's scratch folder.
        let scratch = work.join("target").join(".ceo-tmp");
        std::fs::create_dir_all(&scratch).unwrap();
        // A batch file, because cmd does not understand the quoting std applies to a nested command line.
        let batch = format!("echo x > \"{0}\\started\"\r\npowershell -NoProfile -NonInteractive -Command Start-Sleep -Seconds 8\r\necho x > \"{0}\\late\"\r\n", scratch.display());
        std::fs::write(work.join("late.bat"), batch).unwrap();
        let argv = ["cmd", "/c", "start /b cmd /c late.bat & powershell -NoProfile -NonInteractive -Command Start-Sleep -Seconds 30"].map(String::from);
        let started = Instant::now();
        let out = crate::sandbox::run(&argv, &work, Duration::from_secs(3), &AtomicBool::new(false)).unwrap();
        assert!(out.timed_out && started.elapsed() < Duration::from_secs(10), "timed_out={} code={:?} after {:?}: {}", out.timed_out, out.code, started.elapsed(), out.output);
        std::thread::sleep(Duration::from_secs(8));
        assert!(scratch.join("started").exists(), "the grandchild never ran: {}", out.output);
        assert!(!scratch.join("late").exists(), "the grandchild outlived the job");
        let _ = std::fs::remove_dir_all(work);
    }
}
