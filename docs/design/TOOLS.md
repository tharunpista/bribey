# Tool layer rebuild: specification (2027-01-02)

Goal: the same prompt gets the task done with any model (API, local GGUF, subscription CLI),
with few tokens and readable output. Reference: Codex (`codex-rs`), OpenCode (`packages/core/src/tool`).

## One contract, one file per tool

Each tool in `bribey-harness/src/tool/<name>.rs` gives:
- name, and a description that says when to use it and how (with the common mistake to avoid)
- JSON schema with a description on every parameter
- risk: what the permission gate must judge (read, write, command, network, app)
- run(args, context) -> text, or an error that tells the model what to do next

The registry is a list of these. No second list of names for modes, coding runs or subagents:
each tool declares where it is allowed.

Output is bounded in one place (2,000 lines or 50 KB); the full text is saved to a file and named.

## The set (13, down from about 30)

| Tool | Covers today's |
|---|---|
| read | read, list (a folder path lists it) |
| find | glob, find_symbol, find_references, home search |
| grep | grep |
| edit | edit, multi_edit (takes a list of edits) |
| write | write |
| shell | shell, shell_output, shell_stop, git_status, git_diff, run_check |
| todo | todo |
| ask | ask_user |
| web | web_search, web_read, fetch |
| open | open |
| desktop | desktop |
| browser | browser_* |
| task | task (read-only helper) |

Removed: finish (a reply with no tool call ends the turn), enter/exit plan mode (the user's mode
does this), tool_search and keyword deferral (13 tools need neither).
Memory is written by the harness, not chosen by the model.

## One adapter per model kind (bribey-providers)

- Native (API keys, local server, in-process GGUF): schemas in the tools field; calls with ids;
  results returned under the same id.
- Text (subscription CLIs): one shared parser, forgiving about fences and prose, and a
  tool-shaped reply is never printed as the answer.

The engine loop sees the same typed calls from both.

## Build order

1. Contract, registry, adapters, with read, find, grep, edit, write, shell.
2. `scripts/realtest.py` passes on one subscription, one API and one local model.
3. The other seven tools, then delete `tools.rs` and the old lists.
4. One loop for chat, run and helper.

Rebuilt on its own git branch; merged only with the owner's approval.

## Done means

All realtest tasks pass on the three model kinds, and tokens per task are no higher than before.
