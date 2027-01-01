# What Bribey is lacking (checked 2026-12-31)

Status key: BUILDING = an agent is on it; OPEN = not started.

## Chat (terminal)
- Chat has no tools: the TUI calls ask_once with no tool loop (bribey-cli/src/tui.rs, main.rs ask_once). BUILD NEXT.
- Chat output capped at 1,200 tokens per reply; cut-off replies seen. OPEN: configurable output budget.
- Full history resent every turn; long chats fail on small local contexts ("longer than the model context"). BUILDING (context.rs).
- No "open file or link in browser" tool. open.rs written (checks + refusals); not yet wired or confirmed. BUILDING (wiring).
- Served model not recorded in run output or ledger (only the configured name). OPEN.
- Cost parsed for Claude CLI but not shown in the report or the summary. OPEN.
- No streaming replies. OPEN (later).
- Session resume restores chat, not coding runs. OPEN.

## Coding runs (bribey run)
- No shell tool for the model (by design so far). OPEN: sandboxed shell with per-command approval.
- No git status / diff / undo of an applied run. OPEN.
- No regex or glob search; search is literal, 30 hits; symbol lookup is a text heuristic. OPEN.
- No per-action event log (only run-level totals). OPEN.
- Approval prompts only for deletions. OPEN.
- Project instructions file (AGENTS.md) not read. OPEN.
- Failed-run output kept, but no undo command. OPEN.
- Checks cannot be stopped by the first Ctrl-C. OPEN.
- Local Qwen4 run: 1 of 3 visible tests passed; the page had no window.sim. Model quality, not harness. Noted.

## Safety and boundaries
- Checks refuse to run without a sandbox unless --allow-unsandboxed-checks; this machine has no sandbox (AppArmor). USER DECISION.
- apply can write through a symlink already in the project. OPEN (file-boundary follow-up).
- A check can swap a staged file for a symlink before apply. OPEN.
- Provider keys are copied into plain strings at request time. Partly done (lookup_secret); headers still plain. OPEN.
- Remote provider endpoints not required to use HTTPS. OPEN.
- Security-relevant actions not all recorded in the audit log. OPEN.

## Interface
- Esc / Ctrl-C now stop model requests (done); a running check is not stopped. Partly.
- Panic leaves the terminal in raw mode. OPEN.
- No bracketed paste. OPEN.
- --version and help done. Done.

## Models and providers
- Model failover: none. OPEN (later).
- MCP / plugin hooks: none. OPEN (later).
- Codex and Antigravity do not report which model answered. OPEN.
