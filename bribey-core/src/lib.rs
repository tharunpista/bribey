//! bribey-core: the kernel. It owns state, limits and outcomes. Models only propose actions.
//! No network or process code lives here; I/O is behind the `Model` and `Tool` traits.

pub mod events;
pub mod kernel;
pub mod limits;
pub mod model;
pub mod outcome;

pub use kernel::{run, Report, Tool};
pub use limits::Limits;
pub use model::{Message, Model, ModelError, Reply, Role, ToolCall, ToolSpec};
pub use outcome::Outcome;

pub mod protocol;
pub mod runtime;
