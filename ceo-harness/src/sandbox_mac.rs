//! macOS: a Seatbelt profile run by /usr/bin/sandbox-exec. Deny by default; paths go in as `-D` parameters, never
//! into the profile text. Apple marks sandbox-exec deprecated.
//!
//! Limits: file metadata (names, sizes) is readable everywhere, because path lookup needs it. Whether the sysctl
//! rule keeps a command from reading the harness's environment is unproven. Not yet run on a Mac.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "macos")]
pub use super::unix::{spawn, Tree};

pub const MODE: &str = "seatbelt";
pub const NEEDS: &str = "macOS with /usr/bin/sandbox-exec";
const EXEC: &str = "/usr/bin/sandbox-exec";

/// Read and execute. `/private/var/folders` (the user's temp) is deliberately absent.
const SYSTEM: [&str; 10] = [
    "/usr", "/bin", "/sbin", "/System", "/Library", "/opt/homebrew", "/Applications/Xcode.app",
    "/private/etc", "/private/var/db/dyld", "/private/var/select",
];

/// `mach-lookup` names only the user database, so a command cannot ask the security daemon for keychain items.
const BASE: &str = r#"(version 1)
(deny default)
(allow process-exec process-fork)
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(allow sysctl-read)
(deny sysctl-read (sysctl-name-prefix "kern.procargs"))
(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo"))
(allow file-read-metadata)
(allow file-read-data (literal "/"))
(allow file-read* (literal "/dev/null") (literal "/dev/zero") (literal "/dev/random") (literal "/dev/urandom"))
(allow file-write-data (literal "/dev/null"))
"#;

pub fn supported() -> bool {
    Path::new(EXEC).is_file()
}

/// The folders no command may touch, even if a broader grant covers them.
fn secrets(home: &Path, settings: Option<PathBuf>) -> Vec<PathBuf> {
    let mut s: Vec<PathBuf> = [".ssh", ".aws", ".config/bribey", "Library/Keychains"].iter().map(|p| home.join(p)).collect();
    s.push("/Library/Keychains".into());
    // The vault lives in the settings folder, wherever BRIBEY_HOME points it.
    s.extend(settings);
    s
}

/// The profile and its `-D` definitions: read `reads`, read and write `root`, nothing under `denied`, no network.
fn profile(root: &Path, reads: &[PathBuf], denied: &[PathBuf]) -> io::Result<(String, Vec<String>)> {
    let mut text = String::from(BASE);
    let mut defines = Vec::new();
    let mut rule = |key: String, path: &Path, verb: &str| -> io::Result<()> {
        let path = path.to_str().ok_or_else(|| io::Error::other("a sandbox path is not valid UTF-8"))?;
        defines.push(format!("{key}={path}"));
        text.push_str(&format!("({verb} (subpath (param \"{key}\")))\n"));
        Ok(())
    };
    for (i, p) in reads.iter().enumerate() {
        rule(format!("R{i}"), p, "allow file-read*")?;
    }
    rule("ROOT".into(), root, "allow file-read* file-write*")?;
    // Last, because the last matching rule wins.
    for (i, p) in denied.iter().enumerate() {
        rule(format!("D{i}"), p, "deny file-read* file-write*")?;
    }
    text.push_str("(deny network*)\n");
    Ok((text, defines))
}

/// Seatbelt matches resolved paths (`/tmp` is `/private/tmp`). A path that does not exist stays as written.
fn resolved(p: PathBuf) -> PathBuf {
    fs::canonicalize(&p).unwrap_or(p)
}

/// The command that runs `argv` confined to `root`; the caller sets its folder, environment and pipes.
#[cfg(target_os = "macos")]
pub fn wrap(argv: &[String], root: &Path) -> io::Result<Command> {
    let home = resolved(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?.into());
    let reads = SYSTEM.iter().map(PathBuf::from).chain(super::toolchains().into_iter().map(|(p, _)| p));
    build(argv, &fs::canonicalize(root)?, &home, reads.map(resolved).collect(), crate::permission::home())
}

fn build(argv: &[String], root: &Path, home: &Path, reads: Vec<PathBuf>, settings: Option<PathBuf>) -> io::Result<Command> {
    if argv.is_empty() {
        return Err(io::Error::other("empty command"));
    }
    if home.starts_with(root) {
        return Err(io::Error::other("refusing to make the home folder, or a parent of it, writable to a check"));
    }
    let denied: Vec<PathBuf> = secrets(home, settings).into_iter().map(resolved).collect();
    let (text, defines) = profile(root, &reads, &denied)?;
    let mut command = Command::new(EXEC);
    command.arg("-p").arg(text);
    for d in defines {
        command.arg("-D").arg(d);
    }
    command.arg("--").args(argv);
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(root: &str, home: &str) -> io::Result<Vec<String>> {
        let c = build(&["echo".into(), "hi".into()], root.as_ref(), home.as_ref(), vec!["/usr".into()], Some("/nowhere/vault".into()))?;
        Ok(c.get_args().map(|a| a.to_string_lossy().into_owned()).collect())
    }

    #[test]
    fn profile_denies_by_default_and_paths_are_parameters() {
        let odd = "/nowhere/p\")(allow default)(\"";
        let a = args(odd, "/nowhere/home").unwrap();
        assert_eq!(a[0], "-p");
        let text = &a[1];
        assert!(text.contains("(deny default)") && text.ends_with("(deny network*)\n"));
        assert!(!text.contains("nowhere") && !text.contains("(allow default)"), "a path reached the profile text: {text}");
        assert!(a.contains(&format!("ROOT={odd}")));
        for secret in [".ssh", ".aws", ".config/bribey", "Library/Keychains"] {
            assert!(a.iter().any(|x| x.ends_with(&format!("=/nowhere/home/{secret}"))), "{secret}");
        }
        assert!(a.iter().any(|x| x.ends_with("=/nowhere/vault")));
        assert!(text.rfind("(deny file-read*") > text.rfind("(allow file-read*"));
        assert_eq!(a[a.len() - 3..], ["--", "echo", "hi"]);
    }

    #[test]
    fn the_home_folder_is_never_the_writable_root() {
        assert!(args("/nowhere", "/nowhere/home").is_err());
        assert!(args("/", "/nowhere/home").is_err());
    }

    /// Runs on a Mac only.
    #[cfg(target_os = "macos")]
    #[test]
    fn seatbelt_confines_files_and_network() {
        let base = fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("ceo-seatbelt-{}", std::process::id()));
        let work = base.join("work");
        fs::create_dir_all(&work).unwrap();
        let sh = |script: &str| {
            let argv = ["/bin/sh", "-c", script].map(String::from);
            wrap(&argv, &work).unwrap().current_dir(&work).status().unwrap().success()
        };
        assert!(sh("echo ok > in.txt && cat in.txt > /dev/null"));
        assert!(!sh("echo no > ../out.txt") && !base.join("out.txt").exists());
        let ssh = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".ssh");
        if fs::read_dir(ssh).is_ok() {
            assert!(!sh("ls \"$HOME/.ssh\" >/dev/null"));
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!sh(&format!("/usr/bin/nc -z 127.0.0.1 {port}")));
        let _ = fs::remove_dir_all(base);
    }
}
