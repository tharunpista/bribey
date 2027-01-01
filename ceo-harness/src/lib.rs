//! ceo-harness: the parts that touch the disk and run processes. The kernel loop itself is in ceo-core.
//!
//! workspace  staged copies, secret and path rules
//! changes    manifest, conflict check, all-or-nothing apply with rollback, unified patch
//! diff       line diff used for the patch file
//! verify     the contract and the outcome decision, check runner with time limits
//! tools      the one tool registry for chat and coding runs (each checks its own scope and budget)
//! ledger     append-only JSON Lines events with per-stage timings
//! skills     TOML skill files loaded from disk on each run
//! sandbox    Landlock and seccomp confinement for checks
//! permission allow, ask or deny for every model action, and the audit log
//! run        one task end to end

pub mod approval;
pub mod changes;
pub mod diff;
pub mod ledger;
pub mod permission;
pub mod run;
pub mod sandbox;
pub mod skills;
pub mod tools;
pub mod verify;
pub mod workspace;

pub use approval::{Approver, DenyAll, TerminalApprover};
pub use run::{run_task, TaskReport, TaskSpec};
pub use verify::Contract;
