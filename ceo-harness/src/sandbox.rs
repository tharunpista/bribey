//! Check confinement without user namespaces: Landlock for files, seccomp for sockets. Raw libc syscalls.
//!
//! Limits: Landlock does not mediate metadata changes (chmod, utime) or access() outside the granted paths.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// <linux/landlock.h>, not in libc.
const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
const FILE_ONLY: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV;
const READ: u64 = READ_FILE | READ_DIR;
const RUN: u64 = READ | EXECUTE;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

// <linux/audit.h>
#[cfg(target_arch = "x86_64")]
const ARCH: Option<u32> = Some(0xC000_003E);
#[cfg(target_arch = "aarch64")]
const ARCH: Option<u32> = Some(0xC000_00B7);
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
const ARCH: Option<u32> = None;

fn abi() -> i64 {
    // SAFETY: version query (flag 1) takes no pointers.
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) }
}

/// ABI 3 is the first that stops truncate() outside the writable folder.
pub fn supported() -> bool {
    ARCH.is_some() && abi() >= 3
}

/// What a check may touch besides its own folder. Landlock cannot subtract from a grant, so the home folder
/// entries are single toolchain folders, never a parent that also holds credentials.
fn grants() -> Vec<(PathBuf, u64)> {
    let mut g: Vec<(PathBuf, u64)> = Vec::new();
    let mut add = |p: PathBuf, a: u64| g.push((p, a));
    for p in ["/usr", "/bin", "/sbin", "/lib", "/lib64"] {
        add(p.into(), RUN);
    }
    add("/etc".into(), READ);
    add("/proc".into(), READ); // other processes' environ stays closed: Landlock restricts ptrace access
    add("/dev/null".into(), READ_FILE | WRITE_FILE | TRUNCATE);
    for p in ["/dev/zero", "/dev/random", "/dev/urandom"] {
        add(p.into(), READ_FILE);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cargo = std::env::var_os("CARGO_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|h| h.join(".cargo")));
    if let Some(c) = cargo {
        add(c.join("bin"), RUN);
        for p in ["registry", "git", "config", "config.toml", ".package-cache", ".package-cache-mutate"] {
            add(c.join(p), READ);
        }
    }
    if let Some(h) = home {
        for p in [".rustup/toolchains", ".nvm/versions"] {
            add(h.join(p), RUN);
        }
        add(h.join(".rustup/settings.toml"), READ);
        add(h.join(".npm/_cacache"), READ);
    }
    g
}

fn ruleset(root: &Path) -> io::Result<OwnedFd> {
    let abi = abi();
    // Every filesystem right this ABI knows is denied unless a rule grants it.
    let all: u64 = match abi {
        ..=2 => return Err(io::Error::other("Landlock ABI 3 or newer is required")),
        3 | 4 => (1 << 15) - 1,
        _ => (1 << 16) - 1,
    };
    // ABI 6: no signals or abstract Unix sockets to processes outside the check.
    let attr = RulesetAttr { handled_access_fs: all, handled_access_net: 0, scoped: if abi >= 6 { 3 } else { 0 } };
    let size: usize = if abi >= 6 { 24 } else { 8 };
    // SAFETY: attr outlives the call and is at least `size` bytes.
    let fd = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr as *const RulesetAttr, size, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };

    let root = fs::canonicalize(root)?;
    if let Some(home) = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok()) {
        if home.starts_with(&root) {
            return Err(io::Error::other("refusing to make the home folder, or a parent of it, writable to a check"));
        }
    }
    for (path, access) in grants().into_iter().chain([(root, all)]) {
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let allowed = if file.metadata()?.is_dir() { access } else { access & FILE_ONLY };
        let rule = PathBeneath { allowed_access: allowed & all, parent_fd: file.as_raw_fd() };
        // SAFETY: rule and both descriptors are live; rule type 1 is PATH_BENEATH.
        let r = unsafe { libc::syscall(libc::SYS_landlock_add_rule, fd.as_raw_fd(), 1u32, &rule as *const PathBeneath, 0u32) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fd)
}

/// Seccomp program: EPERM for non-AF_UNIX sockets, for connect() (a Unix socket such as docker's or the user
/// systemd bus would otherwise run commands outside the sandbox) and for io_uring (bypasses the filter).
fn filter(arch: u32) -> Vec<libc::sock_filter> {
    const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    const JEQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
    const JGE: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
    const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
    let op = |code, k, jt, jf| libc::sock_filter { code, jt, jf, k };
    let deny = op(RET, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32, 0, 0);
    let allow = op(RET, libc::SECCOMP_RET_ALLOW, 0, 0);
    // seccomp_data: nr at 0, arch at 4, args[0] low word at 16.
    let mut f = vec![op(LOAD, 4, 0, 0), op(JEQ, arch, 1, 0), deny, op(LOAD, 0, 0, 0)];
    if cfg!(target_arch = "x86_64") {
        f.extend([op(JGE, 0x4000_0000, 0, 1), deny]); // x32 numbers
    }
    for nr in [libc::SYS_connect, libc::SYS_io_uring_setup] {
        f.extend([op(JEQ, nr as u32, 0, 1), deny]);
    }
    f.extend([
        op(JEQ, libc::SYS_socket as u32, 2, 0),
        op(JEQ, libc::SYS_socketpair as u32, 1, 0),
        allow,
        op(LOAD, 16, 0, 0),
        op(JEQ, libc::AF_UNIX as u32, 0, 1),
        allow,
        deny,
    ]);
    f
}

/// Confines the process `cmd` will start, and everything it starts. Any failure stops the spawn.
pub fn confine(cmd: &mut Command, root: &Path) -> io::Result<()> {
    let arch = ARCH.ok_or_else(|| io::Error::other("no seccomp filter for this architecture"))?;
    let fd = ruleset(root)?;
    let mut program = filter(arch);
    let hook = move || {
        let prog = libc::sock_fprog { len: program.len() as u16, filter: program.as_mut_ptr() };
        // SAFETY: only async-signal-safe syscalls between fork and exec, on data built before the fork.
        let ok = unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
                && libc::syscall(libc::SYS_landlock_restrict_self, fd.as_raw_fd(), 0u32) == 0
                && libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog as *const libc::sock_fprog) == 0
        };
        if ok {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    // SAFETY: the hook allocates nothing and takes no locks.
    unsafe {
        cmd.pre_exec(hook);
    }
    Ok(())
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

/// `/tmp` is closed inside the sandbox, so temporary files go under the project's `target/`.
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

/// The only way the model runs a command: argv, no shell, always confined to `root`. There is no unsandboxed
/// fallback, and `--allow-unsandboxed-checks` does not apply here.
// shortcut: a child that calls setsid outlives the group kill (still confined); use a cgroup if that matters.
pub fn run(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool) -> Result<ShellOutput, String> {
    let mut command = command(argv, root)?;
    let program = &argv[0];
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let mut child = command.spawn().map_err(|e| format!("cannot start {program}: {e}"))?;
    let group = -(child.id() as i32);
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
    // SAFETY: a plain syscall on the group this child leads; it also ends anything left running in the background.
    unsafe { libc::kill(group, libc::SIGKILL) };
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

/// The confined command, ready to spawn: its own process group, output piped.
pub(crate) fn command(argv: &[String], root: &Path) -> Result<Command, String> {
    if crate::verify::sandbox_mode() != "landlock+seccomp" {
        return Err("no OS sandbox is available on this linux kernel (Linux with Landlock ABI 3+ and seccomp); shell commands do not run".into());
    }
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let mut command = Command::new(program);
    command.args(args).current_dir(root).env_clear();
    for key in ["PATH", "LANG", "LC_ALL", "TERM"] {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    // HOME moves below, so rustup and cargo are told where their toolchains and registry are.
    for (key, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let real = std::env::var_os(key).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(folder).into()));
        if let Some(real) = real {
            command.env(key, real);
        }
    }
    command.env("PYTHONDONTWRITEBYTECODE", "1");
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    temp_inside(root)
        .and_then(|tmp| {
            // Caches tools drop in HOME must not land among the project's files.
            command.env("TMPDIR", &tmp).env("HOME", &tmp);
            confine(&mut command, root)
        })
        .map_err(|e| format!("cannot sandbox: {e}"))?;
    Ok(command)
}

#[cfg(test)]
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
