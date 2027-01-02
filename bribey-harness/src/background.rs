//! Background shell jobs. They live as long as the process, not one chat turn, so the table is a static.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use crate::sandbox::Child;
#[cfg(not(windows))]
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MAX_RUNNING: usize = 4;
/// Under `read`'s file limit even if every byte becomes a 3-byte replacement character.
const MAX_OUTPUT: usize = 3 * 1024 * 1024;

#[derive(Default)]
struct State {
    /// The child was waited for, so its group id may no longer be ours to signal.
    reaped: bool,
    /// How it ended, once its output is on disk.
    done: Option<String>,
}

struct Job {
    root: PathBuf,
    file: PathBuf,
    tree: crate::sandbox::Tree,
    state: Mutex<State>,
}

static JOBS: Mutex<Vec<Arc<Job>>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn kill(job: &Job, state: &State) {
    // A reaped child's group id may already belong to someone else.
    if !state.reaped {
        job.tree.kill();
    }
}

/// Statics are never dropped, so live jobs are killed here when the process exits. Windows needs no hook: the
/// system closes the job handle of a dead process, which kills the tree.
// shortcut: death by signal skips this. Linux PR_SET_PDEATHSIG then ends the command but not its children; macOS
// has no equivalent, so a job outlives a killed bribey there.
#[cfg(unix)]
extern "C" fn kill_all() {
    if let Ok(jobs) = JOBS.try_lock() {
        for job in jobs.iter() {
            if let Ok(state) = job.state.try_lock() {
                kill(job, &state);
            }
        }
    }
}

/// Starts the command, its output going to `out`, and returns the job number at once.
pub fn start(argv: &[String], root: &Path, out: (PathBuf, File), cancel: &AtomicBool, protect: bool) -> Result<usize, String> {
    let mut jobs = lock(&JOBS);
    if jobs.iter().filter(|j| lock(&j.state).done.is_none()).count() >= MAX_RUNNING {
        return Err(format!("{MAX_RUNNING} background jobs are already running; stop one with shell_stop"));
    }
    let mut command = crate::sandbox::command(argv, root, protect)?;
    // SAFETY: prctl is async-signal-safe and allocates nothing.
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| match libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        });
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    #[cfg(unix)]
    {
        static AT_EXIT: std::sync::Once = std::sync::Once::new();
        // SAFETY: the handler only takes locks without waiting and sends signals.
        AT_EXIT.call_once(|| unsafe {
            libc::atexit(kill_all);
        });
    }
    // The parent-death signal follows the spawning thread, so the thread that spawns also waits.
    let (sent, received) = mpsc::channel();
    let (file, root) = (out.0, root.to_path_buf());
    let sink = out.1;
    let program = argv[0].clone();
    std::thread::spawn(move || match crate::sandbox::spawn(&mut command) {
        Ok((child, tree)) => {
            let job = Arc::new(Job { root, file, tree, state: Mutex::default() });
            let _ = sent.send(Ok(job.clone()));
            wait(child, &job, sink);
        }
        Err(e) => {
            let _ = sent.send(Err(format!("cannot start {program}: {e}")));
        }
    });
    let job = received.recv().map_err(|_| "cannot start the job".to_string())??;
    jobs.push(job);
    Ok(jobs.len())
}

fn copy(pipe: Option<impl Read + Send + 'static>, into: Arc<Mutex<(File, usize)>>) {
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        // Past the limit the pipe is still read, so the command never blocks on it.
        while let Ok(n @ 1..) = pipe.read(&mut chunk) {
            let mut sink = lock(&into);
            let room = MAX_OUTPUT.saturating_sub(sink.1);
            let _ = sink.0.write_all(&chunk[..n.min(room)]);
            if sink.1 <= MAX_OUTPUT && n > room {
                let _ = sink.0.write_all(b"\n[output limit reached; later output is dropped]\n");
            }
            sink.1 = sink.1.saturating_add(n);
        }
    });
}

fn wait(mut child: Child, job: &Job, sink: File) {
    let sink = Arc::new(Mutex::new((sink, 0)));
    copy(child.stdout.take(), sink.clone());
    copy(child.stderr.take(), sink.clone());
    let how = loop {
        {
            let mut state = lock(&job.state);
            match child.try_wait() {
                Ok(None) => {}
                ended => {
                    // Ends anything the command left running.
                    kill(job, &state);
                    state.reaped = true;
                    break match ended.ok().flatten().and_then(|s| s.code()) {
                        Some(code) => format!("finished with exit {code}"),
                        None => "killed".to_string(),
                    };
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let drained = Instant::now() + Duration::from_millis(500);
    while Arc::strong_count(&sink) > 1 && Instant::now() < drained {
        std::thread::sleep(Duration::from_millis(5));
    }
    lock(&job.state).done = Some(how);
}

/// A job of this project, by number.
fn find(id: u64, root: &Path) -> Result<Arc<Job>, String> {
    let jobs = lock(&JOBS);
    let job = (id as usize).checked_sub(1).and_then(|i| jobs.get(i)).filter(|j| j.root == root);
    job.cloned().ok_or_else(|| format!("there is no job {id}"))
}

/// Whether it still runs or how it ended, and everything written so far.
pub fn output(id: u64, root: &Path) -> Result<(String, String), String> {
    let job = find(id, root)?;
    // Status first: a job seen as finished has all its output on disk.
    let status = lock(&job.state).done.clone().unwrap_or_else(|| "running".into());
    let bytes = std::fs::read(&job.file).map_err(|e| format!("job {id} output: {e}"))?;
    Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
}

/// Kills the job's process tree and waits for it to end.
pub fn stop(id: u64, root: &Path) -> Result<String, String> {
    let job = find(id, root)?;
    {
        let state = lock(&job.state);
        if let Some(how) = &state.done {
            return Ok(format!("job {id} had already {how}"));
        }
        kill(&job, &state);
    }
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        if lock(&job.state).done.is_some() {
            return Ok(format!("job {id} stopped"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(format!("job {id} was sent a kill signal but has not ended yet"))
}

#[cfg(all(test, any(target_os = "macos", windows)))]
mod tests {
    use super::*;

    /// Runs on a Mac or Windows only; Linux covers the same functions through the shell tool's tests.
    #[test]
    fn a_job_starts_reports_output_and_stops() {
        let work = std::env::temp_dir().join(format!("ceo-bg-{}", std::process::id()));
        std::fs::create_dir_all(&work).unwrap();
        let script = if cfg!(windows) { "echo ready & ping -n 30 127.0.0.1 >nul" } else { "echo ready; sleep 30" };
        let shell: [&str; 2] = if cfg!(windows) { ["cmd", "/c"] } else { ["/bin/sh", "-c"] };
        let argv = [shell[0], shell[1], script].map(String::from);
        let file = work.with_extension("out");
        let out = (file.clone(), File::create(&file).unwrap());
        let id = start(&argv, &work, out, &AtomicBool::new(false), false).unwrap() as u64;
        let until = Instant::now() + Duration::from_secs(10);
        while !output(id, &work).unwrap().1.contains("ready") {
            assert!(Instant::now() < until, "no output");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(output(id, &work).unwrap().0, "running");
        assert_eq!(stop(id, &work).unwrap(), format!("job {id} stopped"));
        let _ = std::fs::remove_dir_all(work);
        let _ = std::fs::remove_file(file);
    }
}
