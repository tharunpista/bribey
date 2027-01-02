//! bribey-harness: the parts that touch the disk and run processes. The kernel loop itself is in bribey-core.
//!
//! workspace  staged copies, secret and path rules
//! changes    manifest, conflict check, all-or-nothing apply with rollback, unified patch
//! desktop    reads and operates other programs' windows through accessibility
//! diff       line diff used for the patch file
//! cost       what model calls cost, from reported token counts
//! verify     the contract and the outcome decision, check runner with time limits
//! tools      the one tool registry for chat and coding runs (each checks its own scope and budget)
//! lint       diagnostics for the file a tool just wrote
//! ledger     append-only JSON Lines events with per-stage timings
//! skills     TOML skill files loaded from disk on each run
//! search     the web_search tool, for the endpoint set in the providers file
//! background shell jobs that outlive one chat turn
//! sandbox    confinement for the shell and checks: Landlock+seccomp, Seatbelt, or a Windows Job Object
//! plugins    tools from plugin.toml folders, project ones only when trusted
//! winshell   the user's opt-in to an unconfined shell on Windows
//! permission allow, ask or deny for every model action, and the audit log
//! run        one task end to end
//! subagents  read-only research jobs, shared by chat and coding runs, in parallel for the latter

pub mod approval;
// On platforms other than Linux, macOS and Windows, stubs with the same functions refuse.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), path = "background_off.rs")]
pub mod background;
pub mod browser;
pub mod changes;
pub mod company;
pub mod cost;
pub mod desktop;
pub mod diff;
mod find;
pub mod hooks;
pub mod ledger;
pub mod lint;
pub mod nav;
pub mod permission;
pub mod plugins;
pub mod retrieve;
pub mod run;
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), path = "sandbox_off.rs")]
pub mod sandbox;
mod script;
pub mod search;
pub mod skills;
pub mod subagents;
mod tool;
pub mod tools;
pub mod verify;
pub mod web_read;
pub mod winshell;
pub mod workspace;

pub use approval::{Approver, DenyAll, TerminalApprover};
pub use run::{run_task, run_task_with, TaskReport, TaskSpec};
pub use verify::Contract;

pub mod checkpoint;
