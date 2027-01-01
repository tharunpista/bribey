//! Append-only JSON Lines ledger. One line per event, with milliseconds since the run started, so every
//! stage's time is measured rather than estimated.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};

pub struct Ledger {
    path: PathBuf,
    started: Instant,
}

impl Ledger {
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(Self { path: path.to_path_buf(), started: Instant::now() })
    }

    pub fn record(&self, event: &str, fields: Value) -> io::Result<()> {
        let mut line = json!({"t_ms": self.started.elapsed().as_millis() as u64, "event": event});
        if let (Some(base), Value::Object(extra)) = (line.as_object_mut(), fields) {
            base.extend(extra);
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(file, "{line}")?;
        file.sync_data()
    }
}
