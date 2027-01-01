//! Terminal states of a task. A model's claim of success is never an outcome by itself.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    AlreadySatisfied,
    NotDone(String),
    Blocked(String),
    Conflict(String),
    Error(String),
    Cancelled,
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Done => "DONE",
            Outcome::AlreadySatisfied => "ALREADY_SATISFIED",
            Outcome::NotDone(_) => "NOT_DONE",
            Outcome::Blocked(_) => "BLOCKED",
            Outcome::Conflict(_) => "CONFLICT",
            Outcome::Error(_) => "ERROR",
            Outcome::Cancelled => "CANCELLED",
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Outcome::Done | Outcome::AlreadySatisfied)
    }
}
