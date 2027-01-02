//! The one interface every provider implements. Token counts are `None` when the provider did not report them.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

/// A tool the model may call, with its JSON-schema parameters.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub schema: serde_json::Value,
}

/// A structured call returned by the server (native tool calling), not parsed from text.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub text: String,
    pub tool_call: Option<ToolCall>,
    /// Prompt tokens served from the provider's cache. Reported separately; not counted against the task budget.
    pub cached_prompt_tokens: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// Cost in USD when the provider reports it (the claude CLI does). None otherwise.
    pub cost_usd: Option<f64>,
}

/// Failure categories. Only the transient ones are retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Timeout,
    RateLimited,
    Server,
    Auth,
    BadRequest,
    Unavailable,
    /// The model answered with nothing at all.
    Empty,
    Other,
}

impl ErrorKind {
    pub fn retryable(self) -> bool {
        matches!(self, Self::Timeout | Self::RateLimited | Self::Server | Self::Unavailable)
    }
}

/// HTTP status to category.
pub fn classify_status(code: u16) -> ErrorKind {
    match code {
        429 => ErrorKind::RateLimited,
        401 | 403 => ErrorKind::Auth,
        500..=599 => ErrorKind::Server,
        400..=499 => ErrorKind::BadRequest,
        _ => ErrorKind::Other,
    }
}

/// Transport error text to category. Timeouts are checked first because "connect timed out" also says "connect".
pub fn classify_transport(text: &str) -> ErrorKind {
    let t = text.to_lowercase();
    // Windows reports a socket timeout as "os error 10060" with "did not properly respond", not "timed out".
    if t.contains("timed out") || t.contains("timeout") || t.contains("os error 10060") || t.contains("did not properly respond") {
        ErrorKind::Timeout
    } else if ["refused", "dns", "resolve", "connect", "unreachable"].iter().any(|k| t.contains(k)) {
        ErrorKind::Unavailable
    } else {
        ErrorKind::Other
    }
}

/// A failed model call with its category, so the kernel and the ledger can tell a timeout from a bad key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ModelError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    /// For failures with no category (a parse error). Not retried.
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Other, message)
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub trait Model {
    /// True when the server takes tool schemas, so the kernel need not list the tools in the prompt text.
    fn supports_tools(&self) -> bool {
        false
    }
    /// True when a tool result may carry an image to the model.
    fn accepts_images(&self) -> bool {
        false
    }
    /// The model name the request asks for, for the trace.
    fn requested_model(&self) -> Option<String> {
        None
    }
    /// The model the last reply says served it. Never the requested name.
    fn served_by(&self) -> Option<String> {
        None
    }
    /// The calls of the last reply after the first (`Reply::tool_call`), when a server sent several. Taken once.
    fn more_calls(&mut self) -> Vec<ToolCall> {
        Vec::new()
    }
    /// `tools` is empty when the caller wants plain text (for example `ask`).
    fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], max_tokens: u32) -> Result<Reply, ModelError>;
}
