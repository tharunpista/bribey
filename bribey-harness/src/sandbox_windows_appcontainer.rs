//! The AppContainer launch for Windows. The child runs under the `bribey.sandbox` profile, which has no capabilities,
//! so it has no network. Its files are limited by ACL grants made for one run and removed when the child ends.
//! `CreateProcessW` starts the child suspended with only the stdio pipes inherited, then the child goes into the job.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE,
    REVOKE_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName};
use windows_sys::Win32::Security::{
    FreeSid, SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, SID_AND_ATTRIBUTES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, OpenProcess, GetExitCodeProcess, InitializeProcThreadAttributeList,
    ResumeThread, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};

use super::os::Tree;

/// The profile every sandboxed command runs as. Its name is also the key the SID is derived from.
const PROFILE: &str = "bribey.sandbox";
/// HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS): the profile was created earlier on this account.
const HRESULT_ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;
/// Right to wait on a process; it is the only right a liveness check asks for.
const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
/// PROC_THREAD_ATTRIBUTE_HANDLE_LIST: children inherit only the handles listed, not every inheritable one.
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
const READ_AND_RUN: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;
const MODIFY: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE;

/// The AppContainer SID, freed on drop.
pub struct Sid(*mut std::ffi::c_void);

impl Sid {
    /// Creates the profile, or derives its SID when it already exists. Deriving does not need the profile to exist,
    /// so deriving first would leave a fresh machine without a profile, and CreateProcessW then fails with ERROR_FILE_NOT_FOUND.
    pub fn profile() -> io::Result<Sid> {
        // Parallel callers in one process race on the create; one at a time, the second sees ALREADY_EXISTS.
        static CREATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let name = wide(PROFILE);
        let mut sid = null_mut();
        // SAFETY: the name is a NUL-terminated wide string that outlives the call; no capabilities.
        let created = unsafe { CreateAppContainerProfile(name.as_ptr(), name.as_ptr(), name.as_ptr(), null(), 0, &mut sid) };
        if created == HRESULT_ALREADY_EXISTS {
            // SAFETY: as above; the derived SID is freed by Sid::drop.
            let derived = unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut sid) };
            if derived != 0 {
                return Err(io::Error::other(format!("cannot derive the AppContainer SID (HRESULT {derived:#x})")));
            }
        } else if created != 0 {
            return Err(io::Error::other(format!("cannot create the AppContainer profile (HRESULT {created:#x})")));
        }
        Ok(Sid(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: the SID came from the profile calls above and is freed exactly once.
        unsafe { FreeSid(self.0) };
    }
}

/// Null-terminated UTF-16 for Win32.
fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

/// One ACL edit: grants `access` to the SID on `path` (inherited by children for folders), or revokes it.
fn edit_acl(path: &Path, sid: *mut std::ffi::c_void, mode: i32, access: u32) -> io::Result<()> {
    let target = wide(path);
    let (mut old, mut descriptor) = (null_mut(), null_mut());
    // SAFETY: the out-pointers are valid; the descriptor is freed below with LocalFree.
    let err = unsafe {
        GetNamedSecurityInfoW(target.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, null_mut(), null_mut(), &mut old, null_mut(), &mut descriptor)
    };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: access,
        grfAccessMode: mode,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    };
    let mut new = null_mut();
    // SAFETY: one entry, and `old` stays valid until the descriptor is freed.
    let err = unsafe { SetEntriesInAclW(1, &entry, old, &mut new) };
    let result = match err {
        0 => {
            // SAFETY: `new` is the ACL just built; the path is NUL-terminated.
            let set = unsafe { SetNamedSecurityInfoW(target.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, null_mut(), null_mut(), new, null()) };
            if set == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(set as i32)) }
        }
        e => Err(io::Error::from_raw_os_error(e as i32)),
    };
    // SAFETY: both were allocated by the Win32 calls above and are freed once.
    unsafe {
        LocalFree(new.cast());
        LocalFree(descriptor);
    }
    result
}

/// The ACL grants of one run. Dropping it removes them, so a run that fails still cleans up.
pub struct Grants {
    sid: Sid,
    paths: Vec<PathBuf>,
    /// The journal lists every path granted, so a run that dies before `revoke` is swept by the next start.
    journal: Option<PathBuf>,
}

/// A journal file per run: `bribey-grants-<pid>-<n>.txt` in the temp folder, one granted path per line.
fn next_journal() -> PathBuf {
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    std::env::temp_dir().join(format!("bribey-grants-{}-{n}.txt", std::process::id()))
}

impl Grants {
    fn add(&mut self, path: &Path, access: u32) -> io::Result<()> {
        edit_acl(path, self.sid.0, GRANT_ACCESS, access)?;
        self.paths.push(path.to_path_buf());
        let journal = self.journal.get_or_insert_with(next_journal).clone();
        let text: String = self.paths.iter().map(|p| format!("{}\n", p.display())).collect();
        std::fs::write(journal, text)
    }

    /// Best effort: a folder that cannot be edited is kept in the journal, for the next start to retry.
    fn revoke(&mut self) {
        let mut failed = Vec::new();
        for path in self.paths.drain(..) {
            if edit_acl(&path, self.sid.0, REVOKE_ACCESS, 0).is_err() {
                failed.push(path);
            }
        }
        if let Some(journal) = self.journal.take() {
            if failed.is_empty() {
                let _ = std::fs::remove_file(journal);
            } else {
                let text: String = failed.iter().map(|p| format!("{}\n", p.display())).collect();
                let _ = std::fs::write(journal, text);
            }
        }
    }
}

/// Removes grants left by runs that died before revoking them. A journal whose process is still alive is not touched.
pub fn sweep_stale_grants() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    let mut sid = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix("bribey-grants-").and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        if process_alive(pid) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        if sid.is_none() {
            sid = Sid::profile().ok();
        }
        let Some(sid) = sid.as_ref() else { return };
        let failed: Vec<&str> = text.lines().filter(|p| !p.is_empty() && edit_acl(Path::new(p), sid.0, REVOKE_ACCESS, 0).is_err()).collect();
        if failed.is_empty() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A process that cannot be opened at all has ended; one that refuses the open is treated as alive.
fn process_alive(pid: u32) -> bool {
    // SAFETY: a query handle that is closed at once; no pointers.
    let handle = unsafe { OpenProcess(SYNCHRONIZE_ACCESS, 0, pid) };
    if handle.is_null() {
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32);
    }
    // SAFETY: the handle was just returned by OpenProcess and is closed once.
    unsafe { CloseHandle(handle) };
    true
}

impl Drop for Grants {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// A running AppContainer process: its handle, and the grants removed when it ends.
pub struct Process {
    handle: OwnedHandle,
    pid: u32,
    grants: Grants,
}

/// The child as the rest of the harness sees it: the same fields and methods as `std::process::Child`.
pub struct Child {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    proc: Proc,
}

enum Proc {
    Host(std::process::Child),
    Confined(Process),
}

impl Child {
    /// A command that runs on the host (only after the user's explicit opt-in).
    pub fn host(mut child: std::process::Child) -> Child {
        Child { stdin: child.stdin.take(), stdout: child.stdout.take(), stderr: child.stderr.take(), proc: Proc::Host(child) }
    }

    pub fn id(&self) -> u32 {
        match &self.proc {
            Proc::Host(c) => c.id(),
            Proc::Confined(p) => p.pid,
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match &mut self.proc {
            Proc::Host(c) => c.try_wait(),
            Proc::Confined(p) => p.wait_for(0),
        }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        match &mut self.proc {
            Proc::Host(c) => c.wait(),
            Proc::Confined(p) => p.wait_for(INFINITE).map(|s| s.expect("an infinite wait returns a status")),
        }
    }
}

impl Process {
    /// Waits up to `millis`; None while it still runs. The grants are removed once it has ended.
    fn wait_for(&mut self, millis: u32) -> io::Result<Option<ExitStatus>> {
        // SAFETY: the handle is the live process handle owned by this value.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), millis) } {
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: the handle is live and `code` is writable.
                if unsafe { GetExitCodeProcess(self.handle.as_raw_handle(), &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.grants.revoke();
                Ok(Some(ExitStatus::from_raw(code)))
            }
            WAIT_TIMEOUT => Ok(None),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// What a `Command` asks for, read back for the launch. The command only carries the request; nothing runs through it.
struct Request {
    program: PathBuf,
    command_line: Vec<u16>,
    environment: Vec<u16>,
    scratch: PathBuf,
    read_folders: Vec<PathBuf>,
    /// The command's working folder (the project or the staged copy): read and run only.
    cwd: Option<PathBuf>,
}

fn quote_into(out: &mut Vec<u16>, arg: &OsStr) {
    let units: Vec<u16> = arg.encode_wide().collect();
    let plain = !units.is_empty() && !units.iter().any(|&c| c == u16::from(b' ') || c == u16::from(b'\t') || c == u16::from(b'"'));
    if plain {
        out.extend(units);
        return;
    }
    out.push(u16::from(b'"'));
    let mut backslashes = 0usize;
    for c in units {
        if c == u16::from(b'\\') {
            backslashes += 1;
            continue;
        }
        let pad = if c == u16::from(b'"') { backslashes * 2 + 1 } else { backslashes };
        out.extend(std::iter::repeat_n(u16::from(b'\\'), pad));
        out.push(c);
        backslashes = 0;
    }
    out.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
    out.push(u16::from(b'"'));
}

/// The program as a path: a name is searched on PATH, with .exe and .com tried.
fn resolve(program: &OsStr, path_var: Option<&OsStr>) -> io::Result<PathBuf> {
    let direct = Path::new(program);
    let has_dir = direct.components().count() > 1 || program.to_string_lossy().contains(':');
    let dirs: Vec<PathBuf> = if has_dir { vec![PathBuf::new()] } else { std::env::split_paths(path_var.unwrap_or(OsStr::new(""))).collect() };
    for dir in dirs {
        for ext in ["", ".exe", ".com"] {
            let mut name = program.to_os_string();
            name.push(ext);
            let candidate = if has_dir { PathBuf::from(name) } else { dir.join(name) };
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("cannot find {}", program.to_string_lossy())))
}

/// The environment block: sorted `NAME=value` pairs, each NUL-ended, with one more NUL at the end.
fn environment_block(command: &Command) -> Vec<u16> {
    let mut pairs: Vec<(OsString, OsString)> =
        command.get_envs().filter_map(|(k, v)| v.map(|v| (k.to_os_string(), v.to_os_string()))).collect();
    pairs.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
    let mut block = Vec::new();
    for (key, value) in pairs {
        block.extend(key.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

fn env_value(command: &Command, key: &str) -> Option<OsString> {
    command.get_envs().find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(key)).and_then(|(_, v)| v.map(ToOwned::to_owned))
}

/// The folders a run may read besides its own scratch: the program's folder and cargo's `bin`. The Windows system
/// folder is skipped, since AppContainer tokens can already read it. The registry and the rustup toolchains are not
/// granted: their ACL edit walks thousands of files on every run (about 40 s), so checks that need them do not run
/// confined yet.
fn read_folders(program: &Path, command: &Command) -> Vec<PathBuf> {
    let system = std::env::var_os("SystemRoot").map(|s| PathBuf::from(s).to_string_lossy().to_lowercase());
    let mut folders: Vec<PathBuf> = program.parent().map(Path::to_path_buf).into_iter().collect();
    if let Some(cargo) = env_value(command, "CARGO_HOME") {
        folders.push(PathBuf::from(cargo).join("bin"));
    }
    folders.retain(|f| f.is_dir() && !system.as_ref().is_some_and(|s| f.to_string_lossy().to_lowercase().starts_with(s.as_str())));
    folders.sort();
    folders.dedup();
    // Windows PowerShell's own module folder: the sandboxed powershell cannot load Write-Output without it (read only).
    if let Some(root) = std::env::var_os("SystemRoot") {
        let ps_modules = PathBuf::from(root).join("System32").join("WindowsPowerShell");
        if ps_modules.is_dir() {
            folders.push(ps_modules);
        }
    }
    folders
}

fn request(command: &Command) -> io::Result<Request> {
    let path_var = env_value(command, "PATH").or_else(|| std::env::var_os("PATH"));
    let program = resolve(command.get_program(), path_var.as_deref())?;
    let mut command_line = Vec::new();
    quote_into(&mut command_line, program.as_os_str());
    for arg in command.get_args() {
        command_line.push(u16::from(b' '));
        quote_into(&mut command_line, arg);
    }
    command_line.push(0);
    let scratch = env_value(command, "TMP")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("the command has no scratch folder (TMP)"))?;
    let read_folders = read_folders(&program, command);
    let cwd = command.get_current_dir().map(Path::to_path_buf);
    Ok(Request { environment: environment_block(command), command_line, scratch, read_folders, program, cwd })
}

/// One inheritable pipe: the child's end is inheritable, the parent's end is not.
fn pipe(child_reads: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let attrs = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: both out-pointers are valid and the attributes live through the call.
    if unsafe { CreatePipe(&mut read, &mut write, &attrs, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh handles that nothing else owns.
    let (read, write) = unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) };
    let (child_end, parent_end) = if child_reads { (read, write) } else { (write, read) };
    // SAFETY: the parent end is a live handle; clearing its inherit flag keeps it out of the child.
    if unsafe { SetHandleInformation(parent_end.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((child_end, parent_end))
}

/// What `spawn_suspended` creates: the process and its first thread, both still suspended.
struct Started {
    process: OwnedHandle,
    thread: OwnedHandle,
    pid: u32,
}

/// Starts the command in the AppContainer, inside a new job. Stdio is piped. Grants are made first and removed
/// when the child ends (or when the launch fails).
/// Names the launch step that failed, so a Windows error says which Win32 call returned it.
fn step<T>(what: &str, result: io::Result<T>) -> io::Result<T> {
    result.map_err(|e| io::Error::new(e.kind(), format!("{what}: {e}")))
}

pub fn launch(command: &Command) -> io::Result<(Child, Tree)> {
    let request = step("building the request", request(command))?;
    let mut grants = Grants { sid: step("AppContainer profile", Sid::profile())?, paths: Vec::new(), journal: None };
    step("granting the scratch folder", grants.add(&request.scratch, MODIFY))?;
    if let Some(cwd) = request.cwd.as_deref().filter(|c| c.is_dir()) {
        step("granting the project folder", grants.add(cwd, READ_AND_RUN))?;
    }
    for folder in &request.read_folders {
        // A folder an administrator owns cannot be edited by this user. Program Files is readable by AppContainers
        // by default, so that refusal is skipped; any other error stops the launch.
        match grants.add(folder, READ_AND_RUN) {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {}
            other => other?,
        }
    }
    // pipe() returns (the child's end, our end).
    let (stdin_child, stdin) = step("creating the stdin pipe", pipe(true))?;
    let (stdout_child, stdout) = step("creating the stdout pipe", pipe(false))?;
    let (stderr_child, stderr) = step("creating the stderr pipe", pipe(false))?;
    let inherited = [stdin_child.as_raw_handle(), stdout_child.as_raw_handle(), stderr_child.as_raw_handle()];
    let tree = step("creating the job object", super::os::Tree::new())?;
    let label = format!("starting {} in {}", request.program.display(), request.cwd.as_deref().unwrap_or(&request.scratch).display());
    let started = step(&label, spawn_suspended(&request, grants.sid.0, &inherited));
    // The child's ends must close here, or the pipes never reach end-of-file.
    drop((stdin_child, stdout_child, stderr_child));
    let started = started?;
    tree.adopt(started.process.as_raw_handle())?;
    // SAFETY: the thread is live and suspended; resuming it starts the child, now inside the job.
    if unsafe { ResumeThread(started.thread.as_raw_handle()) } == u32::MAX {
        let err = io::Error::last_os_error();
        tree.kill();
        return Err(err);
    }
    let child = Child {
        stdin: Some(ChildStdin::from(stdin)),
        stdout: Some(ChildStdout::from(stdout)),
        stderr: Some(ChildStderr::from(stderr)),
        proc: Proc::Confined(Process { handle: started.process, pid: started.pid, grants }),
    };
    Ok((child, tree))
}

/// CreateProcessW with the AppContainer (no capability SIDs), the three stdio handles, and nothing else inherited.
fn spawn_suspended(request: &Request, sid: *mut std::ffi::c_void, inherited: &[HANDLE; 3]) -> io::Result<Started> {
    let mut capabilities = SECURITY_CAPABILITIES { AppContainerSid: sid, Capabilities: null_mut::<SID_AND_ATTRIBUTES>(), CapabilityCount: 0, Reserved: 0 };
    let mut size = 0usize;
    // SAFETY: a size query: a null list with two attributes reports the bytes needed.
    unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size) };
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
    // SAFETY: `buffer` holds `size` bytes, aligned for pointers.
    if unsafe { InitializeProcThreadAttributeList(list, 2, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = attach_and_create(request, list, &mut capabilities, inherited);
    // SAFETY: the list was initialised above and is deleted once.
    unsafe { DeleteProcThreadAttributeList(list) };
    result
}

/// The full path with 8.3 short names expanded, without the `\\?\` prefix CreateProcess rejects. A path that cannot be
/// resolved is returned as given, so the launch reports the real error.
fn long_path(path: &Path) -> PathBuf {
    let full = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    match full.to_string_lossy().strip_prefix(r"\\?\") {
        Some(plain) => PathBuf::from(plain),
        None => full,
    }
}

/// Diagnostic for a failed launch: the same CreateProcessW call with one input changed per probe. A probe that starts
/// a process ends it at once. The result shows which input the failure depends on.
fn explain_failure(request: &Request, sid: *mut std::ffi::c_void, inherited: &[HANDLE; 3], application: &[u16], working: &[u16]) -> String {
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_default());
    let system32 = wide(system.join("System32").as_os_str());
    let system_cmd = wide(system.join("System32").join("cmd.exe").as_os_str());
    let command = request.command_line.as_slice();
    let env = Some(request.environment.as_slice());
    let working_text = String::from_utf16_lossy(&working[..working.len() - 1]);
    let results = [
        ("plain", probe(application, command, env, Some(working), None, None)),
        ("ac", probe(application, command, env, Some(working), Some(sid), Some(inherited))),
        ("ac-no-handle-list", probe(application, command, env, Some(working), Some(sid), None)),
        ("ac-cwd-system32", probe(application, command, env, Some(&system32[..]), Some(sid), Some(inherited))),
        ("ac-no-cwd", probe(application, command, env, None, Some(sid), Some(inherited))),
        ("ac-inherited-env", probe(application, command, None, Some(working), Some(sid), Some(inherited))),
        ("ac-system-cmd", probe(&system_cmd, command, env, Some(&system32[..]), Some(sid), Some(inherited))),
    ];
    let summary: Vec<String> = results.iter().map(|(name, result)| format!("{name}={result}")).collect();
    let user = std::env::var("USERNAME").unwrap_or_default();
    format!("probes [cwd={working_text} user={user}]: {}", summary.join(", "))
}

fn last_code() -> String {
    io::Error::last_os_error().raw_os_error().map_or_else(|| "?".to_string(), |c| c.to_string())
}

/// One CreateProcessW with the given inputs, suspended. A process that starts is terminated at once.
/// Returns "ok" or the Win32 error code.
fn probe(
    app: &[u16],
    command: &[u16],
    env: Option<&[u16]>,
    cwd: Option<&[u16]>,
    sid: Option<*mut std::ffi::c_void>,
    handles: Option<&[HANDLE; 3]>,
) -> String {
    let mut capabilities = SECURITY_CAPABILITIES {
        AppContainerSid: sid.unwrap_or(null_mut()),
        Capabilities: null_mut::<SID_AND_ATTRIBUTES>(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let count = u32::from(sid.is_some()) + u32::from(handles.is_some());
    let mut buffer: Vec<usize> = Vec::new();
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    let mut flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
    let mut command = command.to_vec();
    if count == 0 {
        startup.StartupInfo.cb = size_of::<STARTUPINFOW>() as u32;
    } else {
        flags |= EXTENDED_STARTUPINFO_PRESENT;
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        let mut size = 0usize;
        // SAFETY: size query with a null list.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
        // SAFETY: `buffer` holds `size` bytes, aligned for pointers.
        if unsafe { InitializeProcThreadAttributeList(list, count, 0, &mut size) } == 0 {
            return format!("init-list:{}", last_code());
        }
        if sid.is_some() {
            // SAFETY: the capabilities struct lives until CreateProcessW returns.
            unsafe {
                UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize, (&mut capabilities as *mut SECURITY_CAPABILITIES).cast(), size_of::<SECURITY_CAPABILITIES>(), null_mut(), null())
            };
        }
        if let Some(inherited) = handles {
            // SAFETY: the handle array lives until CreateProcessW returns.
            unsafe {
                UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, inherited.as_ptr().cast(), size_of_val(inherited), null_mut(), null())
            };
        }
        startup.lpAttributeList = list;
    }
    if let Some(inherited) = handles {
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = inherited[0];
        startup.StartupInfo.hStdOutput = inherited[1];
        startup.StartupInfo.hStdError = inherited[2];
    }
    let env_ptr: *const std::ffi::c_void = env.map_or(null(), |e| e.as_ptr().cast());
    let cwd_ptr: *const u16 = cwd.map_or(null(), |c| c.as_ptr());
    // SAFETY: every pointer is a NUL-terminated block or a struct that lives through the call.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let created = unsafe {
        CreateProcessW(app.as_ptr(), command.as_mut_ptr(), null(), null(), 1, flags, env_ptr, cwd_ptr, (&startup as *const STARTUPINFOEXW).cast(), &mut info)
    };
    if count > 0 {
        // SAFETY: the list was initialised above and is deleted once.
        unsafe { DeleteProcThreadAttributeList(buffer.as_mut_ptr().cast()) };
    }
    if created == 0 {
        return format!("error:{}", last_code());
    }
    // SAFETY: CreateProcessW returned fresh handles; they are terminated and closed here.
    unsafe {
        TerminateProcess(info.hProcess, 1);
        drop(OwnedHandle::from_raw_handle(info.hProcess));
        drop(OwnedHandle::from_raw_handle(info.hThread));
    }
    "ok".to_string()
}

fn attach_and_create(
    request: &Request,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
    capabilities: &mut SECURITY_CAPABILITIES,
    inherited: &[HANDLE; 3],
) -> io::Result<Started> {
    // SAFETY: the list has room for two attributes; the values live until CreateProcessW returns.
    let ok = unsafe {
        UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            (capabilities as *mut SECURITY_CAPABILITIES).cast(),
            size_of::<SECURITY_CAPABILITIES>(),
            null_mut(),
            null(),
        ) != 0
            && UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                inherited.as_ptr().cast(),
                size_of_val(inherited),
                null_mut(),
                null(),
            ) != 0
    };
    if !ok {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a plain C struct for which all zeroes is the default.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherited[0];
    startup.StartupInfo.hStdOutput = inherited[1];
    startup.StartupInfo.hStdError = inherited[2];
    startup.lpAttributeList = list;
    // Long paths: a DOS 8.3 name (such as RUNNER~1) can fail to resolve under the AppContainer token.
    let application = wide(long_path(&request.program).as_os_str());
    let working = request.cwd.as_deref().filter(|c| c.is_dir()).unwrap_or(request.scratch.as_path());
    let working = wide(long_path(working).as_os_str());
    let mut command_line = request.command_line.clone();
    // SAFETY: plain C struct, all zeroes is valid for PROCESS_INFORMATION; filled by CreateProcessW on success.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
    // SAFETY: every pointer is to a NUL-terminated block or a struct that lives through the call; handles are inherited
    // only through the handle list above.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            request.environment.as_ptr().cast(),
            working.as_ptr(),
            (&startup as *const STARTUPINFOEXW).cast(),
            &mut info,
        )
    };
    if created == 0 {
        let error = io::Error::last_os_error();
        let probes = explain_failure(request, capabilities.AppContainerSid, inherited, &application, &working);
        return Err(io::Error::new(error.kind(), format!("{error}; {probes}")));
    }
    // SAFETY: CreateProcessW returned fresh handles that nothing else owns.
    let (process, thread) = unsafe { (OwnedHandle::from_raw_handle(info.hProcess), OwnedHandle::from_raw_handle(info.hThread)) };
    Ok(Started { process, thread, pid: info.dwProcessId })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run that died (its journal names pid 0, which is never alive) leaves its grant; the sweep removes both.
    #[test]
    fn a_crashed_runs_grant_is_swept_at_the_next_start() {
        let dir = std::env::temp_dir().join(format!("bribey-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sid = Sid::profile().unwrap();
        edit_acl(&dir, sid.0, GRANT_ACCESS, READ_AND_RUN).unwrap();
        let acl = |d: &Path| String::from_utf8_lossy(&std::process::Command::new("icacls").arg(d).output().unwrap().stdout).into_owned();
        assert!(acl(&dir).contains("S-1-15-2-"), "the planted grant is missing");
        let journal = std::env::temp_dir().join(format!("bribey-grants-0-{}.txt", std::process::id()));
        std::fs::write(&journal, format!("{}\n", dir.display())).unwrap();
        sweep_stale_grants();
        assert!(!acl(&dir).contains("S-1-15-2-"), "the grant survived the sweep");
        assert!(!journal.exists(), "the journal survived the sweep");
        let _ = std::fs::remove_dir_all(dir);
    }
}
