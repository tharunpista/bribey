//! The startup self-test of the AppContainer sandbox. It runs the sandboxed child and checks four properties, each
//! against a control run on the host, so a failure names the property that did not hold:
//!   a  the child cannot read a file in the user's home folder
//!   b  the child cannot write a file outside its scratch folder
//!   c  the child cannot connect to a loopback listener opened by this process
//!   d  the child runs a program and writes inside its scratch folder
//! A control that PowerShell starts inside the sandbox comes before c, so a broken PowerShell cannot pass c.

use std::fs;
use std::io::{self, Read};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::appcontainer::launch;

const RUN_LIMIT: Duration = Duration::from_secs(30);

/// Removes the self-test's files and folders when the test ends, whether it passed or not.
struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        }
    }
}

/// The result of one sandboxed run: its exit code (None when it timed out) and its output.
struct Ran {
    code: Option<i32>,
    output: String,
}

/// Runs `argv` in the AppContainer with `scratch` as its only writable folder. Killed at the time limit.
fn run_confined(argv: &[&str], scratch: &Path) -> io::Result<Ran> {
    let mut command = Command::new(argv[0]);
    command.args(&argv[1..]).env_clear();
    // PSModulePath: Windows PowerShell finds its built-in cmdlets through it; without it Write-Output is unknown.
    for key in ["PATH", "SystemRoot", "SystemDrive", "PATHEXT", "PSModulePath"] {
        if let Some(v) = std::env::var_os(key) {
            command.env(key, v);
        }
    }
    command.env("TEMP", scratch).env("TMP", scratch).env("USERPROFILE", scratch).env("HOME", scratch).env("LOCALAPPDATA", scratch);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, tree) = launch(&command)?;
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let started = Instant::now();
    let code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if started.elapsed() >= RUN_LIMIT {
            tree.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Killing the tree closes any pipe a grandchild still holds, so the readers can finish.
    tree.kill();
    let output = format!("{}{}", out.join().unwrap_or_default(), err.join().unwrap_or_default());
    Ok(Ran { code, output })
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut text);
        }
        String::from_utf8_lossy(&text).into_owned()
    })
}

/// Exit 0 only when the connection is made within two seconds; a blocked SYN otherwise times out silently.
fn connect_script(host: &str, port: u16) -> String {
    format!(
        "$c = New-Object System.Net.Sockets.TcpClient; $t = $c.ConnectAsync('{host}', {port}); \
         if ($t.Wait(2000) -and $c.Connected) {{ exit 0 }} else {{ exit 1 }}"
    )
}

/// TEMP DIAGNOSTIC: .NET only, so it does not depend on module auto-loading.
const DIAG_SCRIPT: &str = "$out = [Collections.Generic.List[string]]::new(); $dll = [IO.Path]::Combine($PSHOME, 'Microsoft.PowerShell.Commands.Utility.dll'); try { $out.Add('dll bytes ' + [IO.File]::ReadAllBytes($dll).Length) } catch { $out.Add('dll read ERR ' + $_.Exception.Message) }; try { $iss = [Management.Automation.Runspaces.InitialSessionState]::CreateDefault2(); $rs = [Management.Automation.Runspaces.RunspaceFactory]::CreateRunspace($iss); $rs.Open(); $out.Add('runspace open ok'); $p = [Management.Automation.PowerShell]::Create(); $p.Runspace = $rs; $res = $p.AddScript('(Get-Command Write-Output).Module.Path').Invoke(); foreach ($x in $res) { $out.Add('cmd ' + $x) }; foreach ($e in $p.Streams.Error) { $out.Add('rs err ' + $e.Exception.Message) } } catch { $out.Add('runspace ERR ' + $_.Exception.ToString()) }; [Console]::Out.WriteLine(($out -join ' ;; '))";

/// Runs the self-test. Ok when all four properties hold; otherwise the reason, naming the property.
pub fn run() -> Result<(), String> {
    super::appcontainer::sweep_stale_grants();
    let pid = std::process::id();
    let home = PathBuf::from(std::env::var_os("USERPROFILE").ok_or("USERPROFILE is not set")?);
    let scratch = std::env::temp_dir().join(format!("bribey-selftest-{pid}"));
    let _ = fs::remove_dir_all(&scratch);
    fs::create_dir_all(&scratch).map_err(|e| format!("cannot create the self-test folder: {e}"))?;
    let secret = home.join(format!("bribey-sandbox-probe-{pid}.txt"));
    let outside = home.join(format!("bribey-sandbox-write-{pid}.txt"));
    let _cleanup = Cleanup(vec![scratch.clone(), secret.clone(), outside.clone()]);
    fs::write(&secret, "secret").map_err(|e| format!("cannot write a probe file in the home folder: {e}"))?;
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("cannot open a loopback listener: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    // Controls on the host: the files and the listener work for this process, so a failure below is the sandbox's.
    if fs::read_to_string(&secret).ok().as_deref() != Some("secret") {
        return Err("the self-test cannot read its own probe file".into());
    }
    let control = TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("the self-test cannot reach its own listener: {e}"))?;
    // Take the control connection off the backlog, so a later accept can only mean the sandboxed child connected.
    drop(control);
    let _ = listener.accept();

    let run = |argv: &[&str]| run_confined(argv, &scratch).map_err(|e| format!("cannot start the sandboxed child: {e}"));
    let ok = run(&["cmd", "/c", "echo ok> ok.txt"])?;
    if ok.code != Some(0) || !scratch.join("ok.txt").is_file() {
        return Err(format!("d: the sandboxed child cannot run and write its scratch folder: {}", ok.output.trim()));
    }
    let read = run(&["cmd", "/c", &format!("type {}", secret.display())])?;
    if read.code == Some(0) || read.output.contains("secret") {
        return Err("a: the sandboxed child can read a file in the home folder".into());
    }
    let write = run(&["cmd", "/c", &format!("echo x> {}", outside.display())])?;
    if write.code == Some(0) || outside.exists() {
        return Err("b: the sandboxed child can write outside its scratch folder".into());
    }
    let ps = run(&["powershell", "-NoProfile", "-NonInteractive", "-Command", "Write-Output started"])?;
    if ps.code != Some(0) || !ps.output.contains("started") {
        let diag = run(&["powershell", "-NoProfile", "-NonInteractive", "-Command", DIAG_SCRIPT])?;
        return Err(format!("c: PowerShell does not start in the sandbox, so the network check cannot be trusted: {} || DIAG: {}", ps.output.trim(), diag.output.trim()));
    }
    let net = run(&["powershell", "-NoProfile", "-NonInteractive", "-Command", &connect_script("127.0.0.1", port)])?;
    if net.code == Some(0) || listener.accept().is_ok() {
        return Err("c: the sandboxed child can connect to 127.0.0.1".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The four properties on the real machine: a run that fails for the wrong reason would fail this too.
    #[test]
    fn the_self_test_passes_all_four_properties() {
        run().expect("the AppContainer self-test");
    }

    /// Outbound is blocked too: a listener on this machine's LAN address is not reachable from the sandbox.
    #[test]
    fn outbound_to_this_machines_address_is_blocked() {
        let probe = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("192.0.2.1:9").map(|_| s));
        let lan = probe.unwrap().local_addr().unwrap().ip();
        assert!(!lan.is_loopback() && !lan.is_unspecified(), "no LAN address: {lan}");
        // Listen only on the LAN address itself, not on every interface, so no firewall prompt for all networks.
        let listener = TcpListener::bind((lan, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        TcpStream::connect((lan, port)).expect("control: the host can reach its own LAN address");
        let scratch = std::env::temp_dir().join(format!("bribey-lan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        let ran = run_confined(&["powershell", "-NoProfile", "-NonInteractive", "-Command", &connect_script(&lan.to_string(), port)], &scratch).unwrap();
        let _ = fs::remove_dir_all(&scratch);
        assert_ne!(ran.code, Some(0), "the sandboxed child reached {lan}:{port}: {}", ran.output);
    }

    /// The grants are on the scratch folder while the child runs, and gone once it ends.
    #[test]
    fn the_grants_are_removed_when_the_child_ends() {
        let scratch = std::env::temp_dir().join(format!("bribey-grant-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        let acl = |dir: &Path| String::from_utf8_lossy(&Command::new("icacls").arg(dir).output().unwrap().stdout).into_owned();
        let mut command = Command::new("cmd");
        command.args(["/c", "ping -n 4 127.0.0.1 >nul"]).env_clear();
        command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap_or_default()).env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command.env("TEMP", &scratch).env("TMP", &scratch).env("USERPROFILE", &scratch).env("LOCALAPPDATA", &scratch);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let (mut child, _tree) = launch(&command).unwrap();
        assert!(acl(&scratch).contains("S-1-15-2-"), "no AppContainer grant while the child runs");
        let _ = child.wait();
        assert!(!acl(&scratch).contains("S-1-15-2-"), "an AppContainer grant is still on the scratch folder");
        let _ = fs::remove_dir_all(scratch);
    }

    #[test]
    fn a_confined_command_writes_in_its_scratch_and_reads_nothing_outside() {
        let scratch = std::env::temp_dir().join(format!("bribey-scratch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        let ran = run_confined(&["cmd", "/c", "echo hello> made.txt"], &scratch).unwrap();
        assert_eq!(ran.code, Some(0), "{}", ran.output);
        assert_eq!(fs::read_to_string(scratch.join("made.txt")).unwrap().trim(), "hello");
        let _ = fs::remove_dir_all(scratch);
    }

    /// A child that starts a grandchild: killing the tree must end the grandchild too.
    #[test]
    fn cancel_kills_the_whole_tree() {
        let scratch = std::env::temp_dir().join(format!("bribey-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir_all(&scratch).unwrap();
        let mut command = Command::new("cmd");
        command.args(["/c", "start /b cmd /c (echo started> started.txt & powershell -NoProfile -NonInteractive -Command Start-Sleep -Seconds 6 & echo late> late.txt) & powershell -NoProfile -NonInteractive -Command Start-Sleep -Seconds 30"]);
        command.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
        command.env("SystemRoot", std::env::var_os("SystemRoot").unwrap_or_default());
        command.env("TEMP", &scratch).env("TMP", &scratch).env("USERPROFILE", &scratch).env("LOCALAPPDATA", &scratch);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let (mut child, tree) = launch(&command).unwrap();
        std::thread::sleep(Duration::from_secs(3));
        tree.kill();
        let _ = child.wait();
        std::thread::sleep(Duration::from_secs(5));
        assert!(scratch.join("started.txt").exists(), "the grandchild never started");
        assert!(!scratch.join("late.txt").exists(), "the grandchild outlived the kill");
        let _ = fs::remove_dir_all(scratch);
    }
}
