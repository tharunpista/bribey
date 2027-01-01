//! ceo-harness: the parts that touch the disk and run processes. The kernel loop itself is in ceo-core.
//!
//! workspace  staged copies, secret and path rules
//! changes    manifest, conflict check, all-or-nothing apply with rollback, unified patch
//! diff       line diff used for the patch file
//! cost       what model calls cost, from reported token counts
//! verify     the contract and the outcome decision, check runner with time limits
//! tools      the one tool registry for chat and coding runs (each checks its own scope and budget)
//! ledger     append-only JSON Lines events with per-stage timings
//! skills     TOML skill files loaded from disk on each run
//! search     the web_search tool, for the endpoint set in the providers file
//! background shell jobs that outlive one chat turn
//! sandbox    Landlock and seccomp confinement for checks
//! permission allow, ask or deny for every model action, and the audit log
//! run        one task end to end

pub mod approval;
// Both need Linux system calls; elsewhere a stub with the same functions refuses.
#[cfg_attr(not(target_os = "linux"), path = "background_off.rs")]
pub mod background;
pub mod changes;
pub mod cost;
pub mod diff;
pub mod ledger;
pub mod nav;
pub mod permission;
pub mod run;
#[cfg_attr(not(target_os = "linux"), path = "sandbox_off.rs")]
pub mod sandbox;
pub mod search;
pub mod skills;
pub mod tools;
pub mod verify;
pub mod workspace;

pub use approval::{Approver, DenyAll, TerminalApprover};
pub use run::{run_task, TaskReport, TaskSpec};
pub use verify::Contract;
