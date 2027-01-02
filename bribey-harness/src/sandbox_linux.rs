//! Linux: Landlock for files, seccomp for sockets. Raw libc syscalls.
//!
//! Limits: Landlock does not mediate metadata changes (chmod, utime) or access() outside the granted paths.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub use super::unix::{spawn, Tree};

#[path = "sandbox_net.rs"]
mod net;

pub const MODE: &str = "landlock+seccomp";
pub const NEEDS: &str = "Linux with Landlock ABI 3+ and seccomp";

/// The command that runs `argv` confined to `root`; the caller sets its folder, environment and pipes.
pub fn wrap(argv: &[String], root: &Path) -> io::Result<Command> {
    wrap_guarded(argv, root, false)
}

pub(crate) fn wrap_guarded(argv: &[String], root: &Path, protect: bool) -> io::Result<Command> {
    let (program, args) = argv.split_first().ok_or_else(|| io::Error::other("empty command"))?;
    let mut command = Command::new(program);
    command.args(args);
    restrict(&mut command, root, None, protect)?;
    Ok(command)
}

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
    for (p, run) in super::toolchains() {
        add(p, if run { RUN } else { READ });
    }
    g
}

/// A check (`tmp` set) also gets that temp folder, the browsers installed outside /usr (their own folders only, not
/// all of /opt), and read access to the hardware list: Chromium's GPU process exits when libpci cannot read it.
fn ruleset(root: &Path, tmp: Option<&Path>, protect: bool) -> io::Result<OwnedFd> {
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
    // A command that can write the settings folder could trust hooks or rewrite the user's rules.
    if crate::permission::home().and_then(|h| fs::canonicalize(h).ok()).is_some_and(|h| h.starts_with(&root)) {
        return Err(io::Error::other("refusing to make the settings folder writable to a command"));
    }
    if let Some(home) = std::env::var_os("HOME").and_then(|h| fs::canonicalize(h).ok()) {
        if home.starts_with(&root) {
            return Err(io::Error::other("refusing to make the home folder, or a parent of it, writable to a check"));
        }
    }
    let browsers = ["/opt/brave.com", "/opt/google/chrome", "/opt/microsoft/msedge"].map(|p| (PathBuf::from(p), RUN));
    let hardware = ["/sys/bus/pci", "/sys/devices"].map(|p| (PathBuf::from(p), READ));
    let extra = tmp.into_iter().flat_map(|t| browsers.clone().into_iter().chain(hardware.clone()).chain([(t.to_path_buf(), all)]));
    const REMOVE_DIR: u64 = 1 << 4;
    const REMOVE_FILE: u64 = 1 << 5;
    let project = if protect { all & !(REMOVE_DIR | REMOVE_FILE) } else { all };
    for (path, access) in grants().into_iter().chain(extra).chain([(root, project)]) {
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
/// `loopback` also allows TCP sockets and hands connect() and listen() to `net`'s supervisor.
fn filter(arch: u32, loopback: bool) -> Vec<libc::sock_filter> {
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
    f.extend([op(JEQ, libc::SYS_io_uring_setup as u32, 0, 1), deny]);
    if loopback {
        let notify = op(RET, libc::SECCOMP_RET_USER_NOTIF, 0, 0);
        for nr in [libc::SYS_connect, libc::SYS_listen] {
            f.extend([op(JEQ, nr as u32, 0, 1), notify]);
        }
        // TCP Fast Open connects from a send call, past the supervisor. Flags are args[3], or args[2] for sendmsg.
        const JSET: u16 = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
        for (nr, flags) in [(libc::SYS_sendto, 40), (libc::SYS_sendmsg, 32), (libc::SYS_sendmmsg, 40)] {
            f.extend([op(JEQ, nr as u32, 0, 4), op(LOAD, flags, 0, 0), op(JSET, libc::MSG_FASTOPEN as u32, 0, 1), deny, allow]);
        }
    } else {
        f.extend([op(JEQ, libc::SYS_connect as u32, 0, 1), deny]);
    }
    f.extend([
        op(JEQ, libc::SYS_socket as u32, 2, 0),
        op(JEQ, libc::SYS_socketpair as u32, 1, 0),
        allow,
        op(LOAD, 16, 0, 0),
        op(JEQ, libc::AF_UNIX as u32, 0, 1),
        allow,
    ]);
    if loopback {
        // Only socket(AF_INET, SOCK_STREAM, 0 or TCP): no UDP, raw or MPTCP, and no IPv6.
        f.extend([
            op(JEQ, libc::AF_INET as u32, 0, 7),
            op(LOAD, 24, 0, 0),
            op((libc::BPF_ALU | libc::BPF_AND | libc::BPF_K) as u16, 0xf, 0, 0),
            op(JEQ, libc::SOCK_STREAM as u32, 0, 4),
            op(LOAD, 32, 0, 0),
            op(JEQ, 0, 1, 0),
            op(JEQ, libc::IPPROTO_TCP as u32, 0, 1),
            allow,
        ]);
    }
    f.push(deny);
    f
}

/// Confines the process `cmd` will start, and everything it starts. Any failure stops the spawn.
pub fn confine(cmd: &mut Command, root: &Path) -> io::Result<()> {
    restrict(cmd, root, None, false)
}

/// A check's own temp folder, removed on drop. It sits directly under /tmp because Unix socket paths stop at
/// about 107 bytes (Chromium aborts on a deeper one); the rest of /tmp stays closed.
pub struct CheckTmp(PathBuf);

impl CheckTmp {
    pub fn path(&self) -> &Path {
        &self.0
    }

    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
            let dir = PathBuf::from(format!("/tmp/bribey-{}-{}-{nanos:x}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            // Fails on anything already there, a planted symlink included.
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for CheckTmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `wrap` for the project's checks, which also get TCP to servers they start on 127.0.0.1 (see `net`) and a short
/// temp folder to set as TMPDIR.
pub fn wrap_check(argv: &[String], root: &Path) -> io::Result<(Command, CheckTmp)> {
    let (program, args) = argv.split_first().ok_or_else(|| io::Error::other("empty command"))?;
    let mut command = Command::new(program);
    command.args(args);
    let tmp = CheckTmp::new()?;
    restrict(&mut command, root, Some(tmp.path()), false)?;
    Ok((command, tmp))
}

// <linux/seccomp.h>: a signal must not restart a call the supervisor has already performed.
const WAIT_KILLABLE_RECV: libc::c_ulong = 1 << 5;

fn restrict(cmd: &mut Command, root: &Path, check_tmp: Option<&Path>, protect: bool) -> io::Result<()> {
    let arch = ARCH.ok_or_else(|| io::Error::other("no seccomp filter for this architecture"))?;
    let fd = ruleset(root, check_tmp, protect)?;
    let mut program = filter(arch, false);
    let mut supervised = match check_tmp {
        Some(_) => Some((net::supervise()?, filter(arch, true))),
        None => None,
    };
    let hook = move || {
        // SAFETY: only async-signal-safe syscalls between fork and exec, on data built before the fork.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(libc::SYS_landlock_restrict_self, fd.as_raw_fd(), 0u32) != 0
            {
                return Err(io::Error::last_os_error());
            }
            if let Some((over, program)) = &mut supervised {
                let prog = libc::sock_fprog { len: program.len() as u16, filter: program.as_mut_ptr() };
                let flags = libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | WAIT_KILLABLE_RECV;
                let op = libc::SECCOMP_SET_MODE_FILTER;
                let listener = libc::syscall(libc::SYS_seccomp, op, flags, &prog as *const libc::sock_fprog);
                if listener >= 0 {
                    let sent = net::send_fd(over.as_raw_fd(), listener as i32);
                    libc::close(listener as i32);
                    return if sent { Ok(()) } else { Err(io::Error::last_os_error()) };
                }
                // No supervisor to be had (a check inside a check has one already): the strict filter below.
            }
            let prog = libc::sock_fprog { len: program.len() as u16, filter: program.as_mut_ptr() };
            if libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog as *const libc::sock_fprog) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: the hook allocates nothing and takes no locks.
    unsafe {
        cmd.pre_exec(hook);
    }
    Ok(())
}
