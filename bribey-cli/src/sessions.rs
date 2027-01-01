//! Saved conversations on disk, and which route one belongs to. Transcripts are private: folder 0700,
//! files 0600, replaced atomically. Errors carry paths and OS messages only, never transcript text.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bribey_providers::{Access, Profile, Wire};

fn at(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

/// Creates the folder, and on Unix tightens one that already exists. Windows has no modes: a folder created here gets
/// an owner-only ACL, and the files in it are private only through the folder.
fn private_dir(dir: &Path) -> Result<(), String> {
    bribey_vault::create_private_dir(dir).map_err(at(dir))?;
    #[cfg(unix)]
    fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).map_err(at(dir))?;
    Ok(())
}

#[cfg(unix)]
fn tighten(path: &Path) -> std::io::Result<()> {
    fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
}

#[cfg(not(unix))]
fn tighten(_: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Options whose new files are 0600 on Unix.
fn private_file() -> OpenOptions {
    let options = OpenOptions::new();
    #[cfg(unix)]
    let options = {
        let mut options = options;
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
    };
    options
}

/// Replaces `path` with `body` through a 0600 temp file in the same folder.
pub(crate) fn write(path: &Path, body: &str) -> Result<(), String> {
    private_dir(path.parent().ok_or("session path has no folder")?)?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = path.with_extension(format!("tmp-{}-{nanos}", std::process::id()));
    let mut file = private_file().write(true).create_new(true).open(&tmp).map_err(at(&tmp))?;
    let done = file.write_all(body.as_bytes()).and_then(|()| file.sync_all()).and_then(|()| fs::rename(&tmp, path));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done.map_err(at(path))
}

/// Appends one JSON line to a 0600 log. One write call, so two processes do not interleave.
pub(crate) fn append(path: &Path, line: &serde_json::Value) -> Result<(), String> {
    private_dir(path.parent().ok_or("session path has no folder")?)?;
    let mut file = private_file().append(true).create(true).open(path).map_err(at(path))?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600)).map_err(at(path))?;
    file.write_all(format!("{line}\n").as_bytes()).and_then(|()| file.sync_data()).map_err(at(path))
}

/// Saved conversations, newest first. Files that do not parse are skipped. Also tightens the permissions of
/// transcripts written by older versions; a failure there comes back as a warning next to the list.
pub(super) fn list(dir: &Path) -> (Vec<(PathBuf, serde_json::Value)>, Option<String>) {
    if !dir.exists() {
        return (vec![], None);
    }
    let mut warning = private_dir(dir).err();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return (vec![], Some(at(dir)(e))),
    };
    let mut out = Vec::new();
    for path in entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")) {
        if let Err(e) = tighten(&path) {
            warning = Some(at(&path)(e));
        }
        if let Some(v) = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()) {
            out.push((path, v));
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.truncate(20);
    (out, warning)
}

/// The route a saved conversation was on, with its saved model, only if it can be used now.
pub(super) fn saved_route(
    v: &serde_json::Value,
    find: impl Fn(&str) -> Result<Profile, String>,
    local_files: impl Fn() -> Vec<String>,
    ready: impl Fn(&Profile) -> Result<String, String>,
) -> Result<Profile, String> {
    let name = v["route"].as_str().ok_or("no route was saved with it")?;
    let mut p = find(name)?;
    match v["model_id"].as_str() {
        Some(id) => {
            p.model = id.to_string();
            p.model_path = v["model_path"].as_str().unwrap_or("").to_string();
        }
        // Older files hold only the shown name: a file name for GGUF, a server's report for other local routes.
        None => {
            let shown = v["model"].as_str().ok_or("no model was saved with it")?;
            if p.wire == Wire::Gguf {
                p.model_path = local_files()
                    .into_iter()
                    .find(|f| Path::new(f).file_name().is_some_and(|n| n == shown))
                    .ok_or_else(|| format!("model file {shown} was not found"))?;
                p.model = shown.to_string();
            } else if p.access != Access::Local {
                p.model = shown.to_string();
            }
        }
    }
    ready(&p).map_err(|why| format!("route {name} is not ready: {why}"))?;
    Ok(p)
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bribey-sessions-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn writes_are_private_and_replace_the_file_whole() {
        let dir = temp("write");
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        let path = dir.join("1.json");
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        write(&path, r#"{"title":"new"}"#).unwrap();
        assert_eq!((mode(&dir), mode(&path)), (0o700, 0o600));
        assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"title":"new"}"#);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temp file left");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_write_is_reported_and_leaves_no_temp_file() {
        let dir = temp("fail");
        let path = dir.join("1.json");
        fs::create_dir_all(path.join("occupied")).unwrap(); // rename onto a non-empty folder fails
        let err = write(&path, "secret words").unwrap_err();
        assert!(err.contains("1.json") && !err.contains("secret words"), "{err}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn listing_tightens_old_transcripts() {
        let dir = temp("list");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1.json");
        fs::write(&path, "{}").unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let (found, warning) = list(&dir);
        assert_eq!((found.len(), warning, mode(&dir), mode(&path)), (1, None, 0o700, 0o600));
        fs::remove_dir_all(dir).unwrap();
    }

    fn api_route() -> Profile {
        bribey_providers::default_profiles().into_iter().find(|p| p.access == Access::Api).unwrap()
    }

    fn restore(v: serde_json::Value, ready: bool) -> Result<Profile, String> {
        saved_route(&v, |_| Ok(api_route()), Vec::new, |_| if ready { Ok(String::new()) } else { Err("no key".into()) })
    }

    #[test]
    fn restore_sets_the_saved_route_and_model() {
        let p = restore(serde_json::json!({"route": "x", "model": "shown", "model_id": "saved-id"}), true).unwrap();
        assert_eq!((p.name, p.model), (api_route().name, "saved-id".to_string()));
        let old = restore(serde_json::json!({"route": "x", "model": "old-id"}), true).unwrap();
        assert_eq!(old.model, "old-id");
    }

    #[test]
    fn restore_refuses_a_route_that_is_not_ready() {
        let err = restore(serde_json::json!({"route": "x", "model": "m"}), false).unwrap_err();
        assert!(err.contains("not ready: no key"), "{err}");
        assert!(restore(serde_json::json!({}), true).is_err());
    }
}
