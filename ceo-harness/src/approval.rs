//! Human approval for risky actions (deleting files). The default answers no, so a headless run can never delete.

pub trait Approver {
    fn approve(&mut self, question: &str) -> bool;
}

/// Refuses everything. Used by default and by runs with no terminal.
pub struct DenyAll;

impl Approver for DenyAll {
    fn approve(&mut self, _question: &str) -> bool {
        false
    }
}

/// Asks on the terminal. Only "y" or "yes" approves. Anything else, or no terminal, is a no.
pub struct TerminalApprover;

impl Approver for TerminalApprover {
    fn approve(&mut self, question: &str) -> bool {
        use std::io::{BufRead, IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            return false;
        }
        eprint!("{question} [y/N] ");
        std::io::stderr().flush().ok();
        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_all_never_approves() {
        assert!(!DenyAll.approve("delete x?"));
    }
}
