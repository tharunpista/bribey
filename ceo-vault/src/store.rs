//! The key store Bribey uses: one encrypted file (`credentials.vault`) holding name -> secret pairs.
//! The passphrase opens it; nothing is written in clear except a names-only index kept by the caller.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::{open, read_file, seal, write_file, Envelope, KekSource, Lock, SecretString, VaultError};

const FILE: &str = "credentials.vault";

pub struct Store {
    home: PathBuf,
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self { home: home.to_path_buf() }
    }

    pub fn exists(&self) -> bool {
        crate::exists(&self.home, FILE).unwrap_or(false)
    }

    /// All stored pairs. An absent vault is an empty store, not an error.
    pub fn load(&self, passphrase: &SecretString) -> Result<BTreeMap<String, SecretString>, VaultError> {
        let Some(bytes) = read_file(&self.home, FILE)? else {
            return Ok(BTreeMap::new());
        };
        let envelope = Envelope::parse(&bytes)?;
        let plain = open(&envelope, KekSource::Passphrase(passphrase))?;
        let map: BTreeMap<String, String> = serde_json::from_slice(plain.expose()).map_err(|_| VaultError::BadPlaintext)?;
        Ok(map.into_iter().map(|(k, v)| (k, SecretString::new(v))).collect())
    }

    /// Replaces the whole vault. The write is verified by reopening it before the old file is replaced.
    pub fn save(&self, passphrase: &SecretString, map: &BTreeMap<String, SecretString>) -> Result<(), VaultError> {
        let _lock = Lock::acquire(&self.home)?;
        let plain: BTreeMap<&str, &str> = map.iter().map(|(k, v)| (k.as_str(), v.expose())).collect();
        let json = zeroize::Zeroizing::new(serde_json::to_vec(&plain).map_err(|_| VaultError::BadPlaintext)?);
        let envelope = seal(&json, KekSource::Passphrase(passphrase))?;
        let bytes = envelope.to_bytes()?;
        write_file(&self.home, FILE, &bytes, |written| {
            let env = Envelope::parse(written)?;
            open(&env, KekSource::Passphrase(passphrase)).map(|_| ())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bribey-store-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn keys_round_trip_and_the_file_holds_no_plaintext_secret() {
        let home = dir("roundtrip");
        let store = Store::new(&home);
        let pass = SecretString::new("correct horse battery".into());
        let mut map = BTreeMap::new();
        map.insert("NVIDIA_API_KEY".to_string(), SecretString::new("nvapi-SECRETVALUE-123".into()));
        store.save(&pass, &map).unwrap();

        let raw = std::fs::read(home.join(FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("SECRETVALUE"), "secret found in clear in the vault file");
        let back = store.load(&pass).unwrap();
        assert_eq!(back["NVIDIA_API_KEY"].expose(), "nvapi-SECRETVALUE-123");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_wrong_passphrase_cannot_open_the_store() {
        let home = dir("wrong");
        let store = Store::new(&home);
        let mut map = BTreeMap::new();
        map.insert("K".to_string(), SecretString::new("v".into()));
        store.save(&SecretString::new("right".into()), &map).unwrap();
        assert!(store.load(&SecretString::new("wrong".into())).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn debug_and_display_never_print_the_secret() {
        let s = SecretString::new("nvapi-SECRETVALUE-123".into());
        assert_eq!(format!("{s:?} {s}"), "[REDACTED] [REDACTED]");
    }

    #[test]
    fn an_absent_store_is_empty_not_an_error() {
        let home = dir("absent");
        let store = Store::new(&home);
        assert!(!store.exists());
        assert!(store.load(&SecretString::new("x".into())).unwrap().is_empty());
    }
}
