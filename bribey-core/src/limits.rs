//! Budgets checked by the kernel before every model call. Exceeding one ends the task with a recorded outcome.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

/// Not Copy or PartialEq: the optional cancel flag is shared state.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_steps: u32,
    pub max_total_tokens: u64,
    pub deadline: Duration,
    pub max_output_tokens: u32,
    pub max_observation_bytes: usize,
    /// The newest this many tool results are sent in full. Older ones are cut to `old_observation_bytes`.
    pub keep_recent_observations: usize,
    pub old_observation_bytes: usize,
    /// Set to true from any thread to stop the run. Checked before every model call and every tool call.
    /// To also stop a call already in flight, give the same flag to the provider (`ProviderModel::cancel`).
    pub cancel: Option<Arc<AtomicBool>>,
    /// The model's context window in tokens, when known. Every request is then fitted into it before it is sent,
    /// and a reply may use all the room the prompt leaves (never less than `max_output_tokens`, or a third of a
    /// window too small for that).
    pub context_tokens: Option<usize>,
    /// Collect one line per model step in `Report::trace`.
    pub trace: bool,
    /// Appended to the system message.
    pub system_context: String,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_steps: 10,
            max_total_tokens: 20_000,
            deadline: Duration::from_secs(600),
            max_output_tokens: 1_200,
            max_observation_bytes: 4_000,
            // Measured on slugify (3 runs each): 2/160 let one run exhaust its budget; 4/600 gave 6 calls every run.
            keep_recent_observations: 4,
            old_observation_bytes: 600,
            cancel: None,
            context_tokens: None,
            trace: false,
            system_context: String::new(),
        }
    }
}
