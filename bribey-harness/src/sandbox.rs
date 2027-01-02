//! The model's shell and the project's checks run confined. One module per platform supplies `MODE`, `supported`,
//! `wrap` (argv to a confined `Command`) and `spawn` (child plus a handle that kills its whole process tree).
//!
//! linux    Landlock and seccomp
//! macos    Seatbelt, through /usr/bin/sandbox-exec
//! windows  a Job Object only: process control, no file or network confinement, so `MODE` is "none"

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
#[path = "sandbox_unix.rs"]
mod unix;

#[cfg(target_os = "linux")]
#[path = "sandbox_linux.rs"]
mod os;
#[cfg(target_os = "macos")]
#[path = "sandbox_mac.rs"]
mod os;
#[cfg(windows)]
#[path = "sandbox_windows.rs"]
mod os;
#[cfg(windows)]
#[path = "sandbox_windows_appcontainer.rs"]
mod appcontainer;
#[cfg(windows)]
#[path = "sandbox_windows_selftest.rs"]
mod selftest;

pub use os::*;

// The profile is text, so its tests also run on Linux.
#[cfg(all(test, target_os = "linux"))]
#[path = "sandbox_mac.rs"]
#[allow(dead_code)]
mod mac_profile;

/// The toolchain folders under the home folder that a confined command may read; true when it may also execute.
/// Single folders only, never a parent that also holds credentials.
#[cfg(unix)]
fn toolchains() -> Vec<(PathBuf, bool)> {
    let mut t = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cargo = std::env::var_os("CARGO_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".cargo")));
    if let Some(c) = cargo {
        t.push((c.join("bin"), true));
        for p in ["registry", "git", "config", "config.toml", ".package-cache", ".package-cache-mutate"] {
            t.push((c.join(p), false));
        }
    }
    if let Some(h) = home {
        for p in [".rustup/toolchains", ".nvm/versions"] {
            t.push((h.join(p), true));
        }
        t.push((h.join(".rustup/settings.toml"), false));
        t.push((h.join(".npm/_cacache"), false));
    }
    t
}

pub struct ShellOutput {
    pub code: Option<i32>,
    pub timed_out: bool,
    /// stdout and stderr together; only the last 3 MiB of a longer output.
    pub output: String,
    /// Bytes lost from the front of `output`.
    pub dropped: usize,
}

/// Under `read`'s file limit even if every byte becomes a 3-byte replacement character.
const KEEP_OUTPUT: usize = 3 * 1024 * 1024;

fn drain(pipe: Option<impl std::io::Read + Send + 'static>, into: Arc<Mutex<(Vec<u8>, usize)>>) {
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut chunk) {
            let mut all = into.lock().unwrap_or_else(|e| e.into_inner());
            all.0.extend_from_slice(&chunk[..n]);
            // Cut in large steps, so the buffer is not shifted on every read.
            if all.0.len() > 2 * KEEP_OUTPUT {
                trim(&mut all);
            }
        }
    });
}

fn trim((bytes, dropped): &mut (Vec<u8>, usize)) {
    let extra = bytes.len().saturating_sub(KEEP_OUTPUT);
    bytes.drain(..extra);
    *dropped += extra;
}

/// The system temp folder is closed inside the sandbox, so temporary files go under the project's `target/`.
fn temp_inside(root: &Path) -> io::Result<PathBuf> {
    let mut dir = fs::canonicalize(root)?;
    for part in ["target", ".ceo-tmp"] {
        dir.push(part);
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            // Never follow a planted symlink out of the project.
            _ if !fs::symlink_metadata(&dir)?.is_dir() => return Err(io::Error::other("target is not a folder")),
            _ => {}
        }
    }
    Ok(dir)
}

/// The only way the model runs a command: argv, no shell, confined to `root`. The one exception is the user's
/// Windows opt-in (`winshell`), which confines nothing; `--allow-unsandboxed-checks` does not apply here.
// shortcut: on Unix a child that calls setsid outlives the group kill (still confined); use a cgroup if that matters.
pub fn run(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool) -> Result<ShellOutput, String> {
    run_guarded(argv, root, timeout, cancel, false)
}

pub(crate) fn run_guarded(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool, protect: bool) -> Result<ShellOutput, String> {
    let mut command = command(argv, root, protect)?;
    let program = &argv[0];
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let (mut child, tree) = spawn(&mut command).map_err(|e| format!("cannot start {program}: {e}"))?;
    let output = Arc::new(Mutex::new((Vec::new(), 0)));
    drain(child.stdout.take(), output.clone());
    drain(child.stderr.take(), output.clone());
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(status);
        }
        timed_out = started.elapsed() >= timeout;
        if timed_out || cancel.load(Ordering::SeqCst) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Also ends anything left running in the background.
    tree.kill();
    let _ = child.wait();
    let drained = Instant::now() + Duration::from_millis(500);
    while Arc::strong_count(&output) > 1 && Instant::now() < drained {
        std::thread::sleep(Duration::from_millis(5));
    }
    if status.is_none() && !timed_out {
        return Err("cancelled".into());
    }
    let mut all = output.lock().unwrap_or_else(|e| e.into_inner());
    trim(&mut all);
    let output = String::from_utf8_lossy(&all.0).into_owned();
    Ok(ShellOutput { code: status.and_then(|s| s.code()), timed_out, output, dropped: all.1 })
}

/// Why the model's shell cannot run here, if it cannot.
fn shell_ready() -> Result<(), String> {
    let confined = MODE != "none" && crate::verify::sandbox_mode() == MODE;
    ready(crate::winshell::here(confined))
}

pub(crate) fn ready(shell: Result<Option<crate::winshell::Shell>, String>) -> Result<(), String> {
    shell?.map(drop).ok_or_else(refusal)
}

pub(crate) fn refusal() -> String {
    format!("no OS sandbox is available on this {} host (needs {NEEDS}){}; shell commands do not run", std::env::consts::OS, self_test_reason())
}

/// Windows names the self-test failure that refused the sandbox; the other platforms add nothing.
#[cfg(windows)]
fn self_test_reason() -> String {
    os::reason().map(|r| format!("; self-test: {r}")).unwrap_or_default()
}

#[cfg(not(windows))]
fn self_test_reason() -> String {
    String::new()
}

/// Windows without a passing self-test: the only commands that run are the user's opt-in, on the host.
fn host_opt_in() -> bool {
    cfg!(windows) && !supported()
}

/// The confined command, ready to `spawn`: output piped, environment cleared.
pub(crate) fn command(argv: &[String], root: &Path, protect: bool) -> Result<Command, String> {
    shell_ready()?;
    let program = argv.first().ok_or("empty command")?;
    let fail = |e: io::Error| format!("cannot sandbox: {e}");
    let mut tmp = temp_inside(root).map_err(|e| format!("cannot prepare the temp folder: {e}"))?;
    let mut dir = root.to_path_buf();
    if cfg!(windows) {
        crate::winshell::settings_outside(root, crate::permission::home().as_deref())?;
        (dir, tmp) = (crate::winshell::windows_dir(&dir)?, crate::winshell::windows_dir(&tmp)?);
    }
    let mut command = if MODE == "none" || host_opt_in() {
        let mut host = Command::new(program);
        host.args(&argv[1..]);
        host
    } else {
        #[cfg(target_os = "linux")]
        let wrapped = wrap_guarded(argv, root, protect);
        #[cfg(not(target_os = "linux"))]
        let wrapped = if protect { return Err("deletion guard unavailable".into()) } else { wrap(argv, root) };
        wrapped.map_err(fail)?
    };
    command.current_dir(dir).env_clear();
    for key in ["PATH", "LANG", "LC_ALL", "TERM"] {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    // HOME moves below, so rustup and cargo are told where their toolchains and registry are.
    let real_home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    for (key, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let real = std::env::var_os(key).or_else(|| real_home.as_ref().map(|h| PathBuf::from(h).join(folder).into()));
        if let Some(real) = real {
            command.env(key, real);
        }
    }
    command.env("PYTHONDONTWRITEBYTECODE", "1");
    // Windows programs fail to start without these.
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "SystemDrive", "PATHEXT"] {
            if let Some(v) = std::env::var_os(key) {
                command.env(key, v);
            }
        }
        command.env("TEMP", &tmp).env("TMP", &tmp).env("USERPROFILE", &tmp);
        // AppContainer launches fail with ERROR_ENVVAR_NOT_FOUND unless LOCALAPPDATA is set; point it at the scratch.
        command.env("LOCALAPPDATA", &tmp);
    }
    // Caches tools drop in HOME must not land among the project's files.
    command.env("TMPDIR", &tmp).env("HOME", &tmp);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // `spawn` does this too; set here as well for a caller that spawns the command itself and kills the group.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    Ok(command)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::verify::{run_checks, sandbox_mode, CheckResult, Contract};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    /// A scratch folder `work` and a sibling `outside`, both writable by the test process.
    fn dirs(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("ceo-sandbox-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (work, outside) = (base.join("work"), base.join("outside"));
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&outside).unwrap();
        (base, work, outside)
    }

    fn check(root: &Path, argv: &[&str]) -> CheckResult {
        assert_eq!(sandbox_mode(), "landlock+seccomp", "these tests need Landlock ABI 3 and seccomp");
        let c = Contract { checks: vec![argv.iter().map(|s| s.to_string()).collect()], ..Default::default() };
        run_checks(&c, root, Duration::from_secs(20), &Default::default()).remove(0)
    }

    fn refused(r: &CheckResult) {
        assert!(r.code.is_some_and(|c| c != 0), "{r:?}");
        assert!(r.output.contains("Permission denied") || r.output.contains("PermissionError"), "{}", r.output);
    }

    #[test]
    fn reading_ssh_is_refused() {
        let ssh = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".ssh");
        assert!(fs::read_dir(&ssh).is_ok(), "the test process itself must be able to list ~/.ssh");
        let (base, work, _) = dirs("ssh");
        // Output is discarded on success, so a broken sandbox does not print key names.
        refused(&check(&work, &["sh", "-c", "ls \"$1\" >/dev/null", "sh", ssh.to_str().unwrap()]));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn writing_in_the_workspace_works_and_outside_is_refused() {
        let (base, work, outside) = dirs("write");
        let r = check(&work, &["sh", "-c", "echo ok > in.txt && echo x > /dev/null && t=$(mktemp) && echo ok > \"$t\""]);
        assert_eq!(r.code, Some(0), "{}", r.output);
        assert_eq!(fs::read_to_string(work.join("in.txt")).unwrap(), "ok\n");
        let target = outside.join("out.txt");
        refused(&check(&work, &["sh", "-c", "echo no > \"$1\"", "sh", target.to_str().unwrap()]));
        assert!(!target.exists());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn tcp_to_localhost_is_refused() {
        let (base, work, _) = dirs("tcp");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        TcpStream::connect(addr).expect("control: the test process can connect");
        listener.accept().unwrap();
        listener.set_nonblocking(true).unwrap();
        let py = format!("import socket; socket.create_connection(('127.0.0.1', {}), 5)", addr.port());
        refused(&check(&work, &["python3", "-c", &py]));
        assert!(listener.accept().is_err());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn udp_is_refused_and_unix_socketpair_works() {
        let (base, work, _) = dirs("udp");
        refused(&check(&work, &["python3", "-c", "import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM)"]));
        let r = check(&work, &["python3", "-c", "import socket; a, b = socket.socketpair(); a.send(b'x'); b.recv(1)"]);
        assert_eq!(r.code, Some(0), "{}", r.output);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn connecting_to_a_host_unix_socket_is_refused() {
        let (base, work, _) = dirs("unix");
        let path = work.join("s");
        let _listener = UnixListener::bind(&path).unwrap();
        UnixStream::connect(&path).expect("control: the test process can connect");
        refused(&check(&work, &["python3", "-c", "import socket; socket.socket(socket.AF_UNIX).connect('s')"]));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn the_harness_environment_is_unreadable_through_proc() {
        let (base, work, _) = dirs("proc");
        let p = format!("/proc/{}/environ", std::process::id());
        refused(&check(&work, &["sh", "-c", "cat \"$1\" >/dev/null", "sh", &p]));
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn the_home_folder_is_never_the_writable_root() {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(confine(&mut Command::new("true"), &home).is_err());
        assert!(confine(&mut Command::new("true"), Path::new("/")).is_err());
    }
}
