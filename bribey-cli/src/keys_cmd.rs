//! `bribey key`: API keys kept in an encrypted vault (from Athena's security layer, see bribey-vault).
//! A key is typed in a hidden prompt; it is never an argument, never printed, and never written in clear.

use std::io::IsTerminal;
use std::path::PathBuf;

use bribey_providers::keys;
use bribey_vault::store::Store;
use bribey_vault::SecretString;

fn home() -> Result<PathBuf, String> {
    keys::home().ok_or_else(|| "HOME is not set".to_string())
}

/// A hidden prompt whose answer is wiped on drop, on every return path.
fn hidden(prompt: &str) -> Result<SecretString, String> {
    rpassword::prompt_password(prompt).map(SecretString::new).map_err(|e| e.to_string())
}

/// The passphrase: `BRIBEY_VAULT_PASSPHRASE` if set, else a hidden prompt (only in a terminal).
fn passphrase(create: bool) -> Result<SecretString, String> {
    let env = std::env::var("BRIBEY_VAULT_PASSPHRASE").ok().map(SecretString::new);
    if let Some(p) = env.filter(|p| !p.expose().is_empty()) {
        if create && p.expose().chars().count() < 8 {
            return Err("use a passphrase of at least 8 characters".into());
        }
        return Ok(p);
    }
    if !std::io::stdin().is_terminal() {
        return Err("the vault needs its passphrase: set BRIBEY_VAULT_PASSPHRASE or run this in a terminal".into());
    }
    let first = hidden("Vault passphrase (hidden): ")?;
    if first.expose().is_empty() {
        return Err("empty passphrase".into());
    }
    if create {
        if first.expose().chars().count() < 8 {
            return Err("use a passphrase of at least 8 characters".into());
        }
        let again = hidden("Type it again (hidden): ")?;
        if again.expose() != first.expose() {
            return Err("the two passphrases do not match; nothing was saved".into());
        }
    }
    Ok(first)
}

/// Opens the vault at startup when it exists, so routes can use the stored keys. Quiet when there is no
/// terminal and no passphrase in the environment: those runs use environment variables only.
pub fn unlock_if_stored() {
    let Ok(dir) = home() else { return };
    let store = Store::new(&dir);
    if !store.exists() {
        return;
    }
    let has_env = std::env::var("BRIBEY_VAULT_PASSPHRASE").map(SecretString::new).is_ok_and(|p| !p.expose().is_empty());
    if !has_env && !std::io::stdin().is_terminal() {
        return;
    }
    match passphrase(false).and_then(|p| store.load(&p).map_err(|e| e.to_string())) {
        Ok(map) => keys::unlock(map),
        Err(e) => eprintln!("keys not unlocked: {e}"),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn save_key(store: &Store, passphrase: &SecretString, name: &str, typed: &str) -> Result<std::collections::BTreeMap<String, SecretString>, String> {
    let key = typed.trim();
    if key.is_empty() {
        return Err("no key entered; nothing was saved".into());
    }
    let mut map = store.load(passphrase).map_err(|e| e.to_string())?;
    map.insert(name.to_string(), SecretString::new(key.to_string()));
    store.save(passphrase, &map).map_err(|e| e.to_string())?;
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// What reaches disk and the screen after a paste: the encrypted vault and the connection check's own words.
    #[test]
    fn a_pasted_key_is_in_no_file_and_no_message() {
        let dir = std::env::temp_dir().join(format!("bribey-paste-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let pass = SecretString::new("correct horse battery".into());
        let map = save_key(&Store::new(&dir), &pass, "PASTE_TEST_KEY", "  sk-PASTEDVALUE-42\n").unwrap();
        assert_eq!(map["PASTE_TEST_KEY"].expose(), "sk-PASTEDVALUE-42");
        assert_eq!(format!("{map:?}").matches("PASTEDVALUE").count(), 0);
        for entry in std::fs::read_dir(&dir).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("PASTEDVALUE"));
        }
        // A server that repeats the key in its refusal: only the status comes back.
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut profile = bribey_providers::default_profiles().into_iter().find(|p| p.access == bribey_providers::Access::Api).unwrap();
        profile.url = format!("http://{}", server.local_addr().unwrap());
        profile.key_env = "PASTE_TEST_KEY".into();
        keys::unlock(map);
        let served = std::thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            let mut request = [0; 4096];
            let n = socket.read(&mut request).unwrap();
            let body = "bad key sk-PASTEDVALUE-42";
            write!(socket, "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            String::from_utf8_lossy(&request[..n]).contains("sk-PASTEDVALUE-42")
        });
        let shown = bribey_providers::probe::probe(&profile, "m", std::time::Duration::from_secs(5), 0).label();
        assert!(served.join().unwrap(), "the key reaches the server");
        assert!(shown.contains("401") && !shown.contains("PASTEDVALUE"), "{shown}");
        keys::lock();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

pub fn cmd(args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        Some("set") => {
            let name = args.get(1).ok_or("usage: bribey key set NAME")?;
            if !valid_name(name) {
                return Err("key names use capital letters, digits and _ (for example NVIDIA_API_KEY)".into());
            }
            let dir = home()?;
            let store = Store::new(&dir);
            let p = passphrase(!store.exists())?;
            let typed = hidden(&format!("API key for {name} (hidden): "))?;
            let map = save_key(&store, &p, name, typed.expose())?;
            let names: Vec<String> = map.keys().cloned().collect();
            keys::write_index(&names).map_err(|e| e.to_string())?;
            // Make the new key usable in this process at once, not only after a restart.
            keys::unlock(map);
            println!("saved {name} (encrypted in {})", dir.join("credentials.vault").display());
            Ok(0)
        }
        Some("list") | None => {
            let names = keys::stored_names();
            if names.is_empty() {
                println!("no keys stored. Add one with: bribey key set NAME");
            } else {
                for n in names {
                    println!("{n}");
                }
            }
            Ok(0)
        }
        Some("remove") => {
            let name = args.get(1).ok_or("usage: bribey key remove NAME")?;
            let dir = home()?;
            let store = Store::new(&dir);
            let p = passphrase(false)?;
            let mut map = store.load(&p).map_err(|e| e.to_string())?;
            if map.remove(name).is_none() {
                return Err(format!("no key named {name}"));
            }
            store.save(&p, &map).map_err(|e| e.to_string())?;
            let names: Vec<String> = map.keys().cloned().collect();
            keys::write_index(&names).map_err(|e| e.to_string())?;
            keys::unlock(map);
            println!("removed {name}");
            Ok(0)
        }
        _ => Err("usage: bribey key set NAME | bribey key list | bribey key remove NAME".into()),
    }
}
