//! Opt-in staged edit journal. Storage belongs to the CLI. Never deserialize a command.
use crate::{TaskSpec, workspace::Snapshot};
use bribey_core::Tool;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{cell::RefCell, rc::Rc};

pub trait Store {
    fn load(&self) -> Result<Option<Value>, String>;
    fn save(&self, state: &Value) -> Result<(), String>;
}

struct Journal {
    store: Box<dyn Store>,
    state: Value,
    failed: bool,
}

struct Recorded {
    inner: Box<dyn Tool>,
    journal: Rc<RefCell<Journal>>,
}

fn editable(name: &str) -> bool {
    matches!(name, "edit" | "multi_edit" | "write")
}

impl Tool for Recorded {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn schema(&self) -> Value {
        self.inner.schema()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn offered(&self) -> bool {
        self.inner.offered()
    }
    fn run(&mut self, args: &Value) -> Result<String, String> {
        let mut j = self.journal.borrow_mut();
        if j.failed {
            return Err("checkpoint unavailable, stop this run".into());
        }
        let out = self.inner.run(args)?;
        j.state["edits"]
            .as_array_mut()
            .unwrap()
            .push(json!({"tool":self.name(),"args":args}));
        if let Err(e) = j.store.save(&j.state) {
            j.failed = true;
            return Err(format!("Edit staged but checkpoint failed: {e}"));
        }
        Ok(out)
    }
}

pub(crate) fn attach(
    store: Box<dyn Store>,
    spec: &TaskSpec,
    before: &Snapshot,
    tools: &mut Vec<Box<dyn Tool>>,
) -> Result<usize, String> {
    let root = spec.source.canonicalize().map_err(|e| e.to_string())?;
    let binding = format!(
        "{:x}",
        Sha256::digest(format!(
            "{root:?}{:?}{:?}{:?}{before:?}",
            spec.goal, spec.contract, spec.provider
        ))
    );
    let state=match store.load()? {
        Some(v) if v["version"]==1 && v["binding"]==binding => v,
        Some(_) => return Err("Checkpoint mismatch. Check workspace, source files, goal, provider and task permissions.".into()),
        None => {
            let v=json!({"version":1,"binding":binding,"edits":[]});
            store.save(&v)?;
            v
        }
    };
    let edits = state["edits"].as_array().ok_or("invalid checkpoint")?;
    let count = edits.len();
    for edit in edits {
        let name = edit["tool"]
            .as_str()
            .filter(|n| editable(n))
            .ok_or("invalid checkpoint action")?;
        let tool = tools
            .iter_mut()
            .find(|t| t.name() == name && t.offered())
            .ok_or("checkpoint tool unavailable")?;
        tool.run(&edit["args"])
            .map_err(|e| format!("checkpoint restore failed: {e}"))?;
    }
    let journal = Rc::new(RefCell::new(Journal {
        store,
        state,
        failed: false,
    }));
    *tools = std::mem::take(tools).into_iter().map(|inner| {
        if editable(inner.name()) {
            Box::new(Recorded { inner, journal: journal.clone() }) as Box<dyn Tool>
        } else { inner }
    }).collect();
    Ok(count)
}
