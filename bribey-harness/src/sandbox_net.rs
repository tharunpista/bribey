//! Loopback TCP for checks, so a check can drive a browser or a local server it starts itself.
//!
//! Neither seccomp (cannot read a sockaddr) nor Landlock (ports only) can say "loopback only", and AppArmor blocks a
//! private network namespace on stock Ubuntu. So `listen` and `connect` are handed to this supervisor, which
//! performs them on its own copy of the socket and address; the check cannot swap either after they are judged.
//! `connect` reaches only a 127.0.0.0/8 address this check listens on: no outside network, and none of the host's
//! own localhost services. AF_UNIX connect stays refused.
//!
//! Trade-off: the check gains a TCP stack (more kernel surface), and a local user could connect to its listener.
// shortcut: IPv4 only (a server must bind 127.0.0.1); and a port stays allowed after its listener closes, so a host
// service that takes it over later in the same check is reachable. Track closes if that ever matters.
// A server whose parent has exited is refused under Yama ptrace_scope 1 (all are at 2+): it fails closed.

use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};

// <linux/seccomp.h>: the ioctls are not in libc.
const NOTIF_RECV: libc::c_ulong = 0xc050_2100;
const NOTIF_SEND: libc::c_ulong = 0xc018_2101;
const NOTIF_ID_VALID: libc::c_ulong = 0x4008_2102;
const _: () = assert!(size_of::<libc::seccomp_notif>() == 80 && size_of::<libc::seccomp_notif_resp>() == 24);

type Listening = Arc<Mutex<HashSet<SocketAddrV4>>>;

/// Room for one descriptor in a control message, aligned for `cmsghdr`.
#[repr(C, align(8))]
struct Control([u8; 32]);

fn message(byte: &mut libc::iovec, control: &mut Control) -> libc::msghdr {
    // SAFETY: all-zero is a valid msghdr.
    let mut m: libc::msghdr = unsafe { std::mem::zeroed() };
    m.msg_iov = byte;
    m.msg_iovlen = 1;
    m.msg_control = control.0.as_mut_ptr().cast();
    // SAFETY: arithmetic only.
    m.msg_controllen = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as _;
    m
}

/// Async-signal-safe: runs between fork and exec.
pub fn send_fd(over: RawFd, fd: RawFd) -> bool {
    let (mut data, mut control) = (0u8, Control([0; 32]));
    let mut byte = libc::iovec { iov_base: (&mut data as *mut u8).cast(), iov_len: 1 };
    let m = message(&mut byte, &mut control);
    // SAFETY: the control buffer holds one header and one descriptor; everything outlives the call.
    unsafe {
        let c = libc::CMSG_FIRSTHDR(&m);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        std::ptr::write_unaligned(libc::CMSG_DATA(c).cast::<RawFd>(), fd);
        libc::sendmsg(over, &m, 0) == 1
    }
}

fn receive_fd(over: RawFd) -> Option<OwnedFd> {
    let (mut data, mut control) = (0u8, Control([0; 32]));
    let mut byte = libc::iovec { iov_base: (&mut data as *mut u8).cast(), iov_len: 1 };
    let mut m = message(&mut byte, &mut control);
    // SAFETY: the buffers outlive the call; a received descriptor is new and owned by nothing else.
    unsafe {
        if libc::recvmsg(over, &mut m, libc::MSG_CMSG_CLOEXEC) != 1 {
            return None;
        }
        let c = libc::CMSG_FIRSTHDR(&m);
        if c.is_null() || (*c).cmsg_type != libc::SCM_RIGHTS {
            return None;
        }
        Some(OwnedFd::from_raw_fd(std::ptr::read_unaligned(libc::CMSG_DATA(c).cast::<RawFd>())))
    }
}

/// The descriptor over which the confined child hands back its listener. The thread ends when every process under
/// the filter has gone, or at once if the child never starts. Closing the listener makes trapped calls fail.
pub fn supervise() -> io::Result<OwnedFd> {
    let mut pair = [0; 2];
    // SAFETY: pair holds the two descriptors the call returns.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: two new descriptors.
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
    std::thread::Builder::new().spawn(move || {
        let Some(listener) = receive_fd(ours.as_raw_fd()) else { return };
        serve(Arc::new(listener));
    })?;
    Ok(theirs)
}

fn serve(listener: Arc<OwnedFd>) {
    let listening = Listening::default();
    loop {
        let mut p = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one live pollfd.
        if unsafe { libc::poll(&mut p, 1, -1) } < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if p.revents & libc::POLLIN == 0 {
            return;
        }
        // SAFETY: the kernel requires a zeroed struct of this size.
        let mut n: libc::seccomp_notif = unsafe { std::mem::zeroed() };
        // SAFETY: n outlives the call. A failure means the caller died; poll again.
        if unsafe { libc::ioctl(listener.as_raw_fd(), NOTIF_RECV as _, &mut n) } != 0 {
            continue;
        }
        // One thread each: a connect into a full backlog must not stop the others.
        let (listener, listening) = (listener.clone(), listening.clone());
        std::thread::spawn(move || {
            let error = handle(listener.as_raw_fd(), &n, &listening).err().map_or(0, |e| -e);
            let mut reply = libc::seccomp_notif_resp { id: n.id, val: 0, error, flags: 0 };
            // SAFETY: reply outlives the call.
            unsafe { libc::ioctl(listener.as_raw_fd(), NOTIF_SEND as _, &mut reply) };
        });
    }
}

fn check(result: libc::c_long) -> Result<libc::c_long, i32> {
    if result < 0 {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EPERM))
    } else {
        Ok(result)
    }
}

/// The caller's socket, as a descriptor of our own.
fn socket_of(listener: RawFd, n: &libc::seccomp_notif) -> Result<OwnedFd, i32> {
    // The notification names a thread; pidfd_open wants its process.
    let status = std::fs::read_to_string(format!("/proc/{}/status", n.pid)).map_err(|_| libc::EPERM)?;
    let process: libc::pid_t =
        status.lines().find_map(|l| l.strip_prefix("Tgid:")).and_then(|v| v.trim().parse().ok()).ok_or(libc::EPERM)?;
    // SAFETY: plain syscalls; each success returns a new descriptor.
    unsafe {
        let pidfd = OwnedFd::from_raw_fd(check(libc::syscall(libc::SYS_pidfd_open, process, 0))? as RawFd);
        // Still blocked in the same call, so the pid was not reused.
        check(libc::ioctl(listener, NOTIF_ID_VALID as _, &n.id).into())?;
        let fd = check(libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), n.data.args[0] as RawFd, 0))?;
        Ok(OwnedFd::from_raw_fd(fd as RawFd))
    }
}

fn ipv4(a: &libc::sockaddr_in) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)), u16::from_be(a.sin_port))
}

/// (family, IPv4 address) of the socket's own end.
fn local(fd: RawFd) -> Result<(i32, SocketAddrV4), i32> {
    // SAFETY: all-zero is valid, and `len` is the buffer's size.
    unsafe {
        let mut a: libc::sockaddr_storage = std::mem::zeroed();
        let mut len = size_of_val(&a) as libc::socklen_t;
        check(libc::getsockname(fd, (&mut a as *mut libc::sockaddr_storage).cast(), &mut len).into())?;
        Ok((a.ss_family.into(), ipv4(&*(&a as *const libc::sockaddr_storage).cast())))
    }
}

fn handle(listener: RawFd, n: &libc::seccomp_notif, listening: &Listening) -> Result<(), i32> {
    let socket = socket_of(listener, n)?;
    let fd = socket.as_raw_fd();
    if i64::from(n.data.nr) == libc::SYS_listen {
        let (family, address) = local(fd)?;
        // An unbound TCP socket reads as 0.0.0.0 and would listen on every interface.
        if family != libc::AF_UNIX && !(family == libc::AF_INET && address.ip().is_loopback()) {
            return Err(libc::EPERM);
        }
        // SAFETY: a plain syscall on our descriptor.
        check(unsafe { libc::listen(fd, n.data.args[1] as i32) }.into())?;
        if family == libc::AF_INET {
            listening.lock().unwrap_or_else(|e| e.into_inner()).insert(address);
        }
        return Ok(());
    }
    // connect
    // SAFETY: all-zero is a valid sockaddr_in.
    let mut to: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let size = size_of_val(&to);
    if (n.data.args[2] as usize) < size {
        return Err(libc::EPERM);
    }
    let ours = libc::iovec { iov_base: (&mut to as *mut libc::sockaddr_in).cast(), iov_len: size };
    let theirs = libc::iovec { iov_base: n.data.args[1] as *mut libc::c_void, iov_len: size };
    // SAFETY: the local vector covers `to`; the remote one is only read, and a bad address is an error.
    let read = unsafe { libc::process_vm_readv(n.pid as libc::pid_t, &ours, 1, &theirs, 1, 0) };
    if read != size as isize
        || i32::from(to.sin_family) != libc::AF_INET
        || !listening.lock().unwrap_or_else(|e| e.into_inner()).contains(&ipv4(&to))
    {
        return Err(libc::EPERM);
    }
    // SAFETY: `to` is the copy that was just judged.
    check(unsafe { libc::connect(fd, (&to as *const libc::sockaddr_in).cast(), size as libc::socklen_t) }.into())?;
    Ok(())
}
