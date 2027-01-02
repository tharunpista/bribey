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

## Findings from the references (read 2027-01-02)

Paths are under `~/Projects/reference/`. OC = `opencode/packages/core/src/tool`, CX = `codex/codex-rs`,
CL = `openclaw/src/agents`.

- **Codex has no read or grep tool.** It gives the model a shell (`CX/core/src/tools/handlers/shell_spec.rs`:
  `exec_command`, `write_stdin`, session ids, `yield_time_ms`, `max_output_tokens`) and `apply_patch`.
  Output keeps head and tail (`CX/utils/head-tail-buffer`).
- **Read** (`OC/plugin/read.ts`, `OC/read-filesystem.ts`, `CL/sessions/tools/read.ts`): `path`, `offset`,
  `limit`; folders are listed; 2,000 lines / 50 KB a page; says where the next page starts; streams large
  files; a NUL byte means binary; the description says the line-number prefix is not file content.
- **Edit** (`OC/plugin/edit.ts`, `CX/apply-patch/src/seek_sequence.rs`, `CL/sessions/tools/edit-diff.ts`):
  match in tiers (exact, typographic punctuation, trailing whitespace) on an LF view; must be unique unless
  replace-all; ambiguity lists the matching lines; a miss returns the closest current lines so no re-read is
  needed, and only if reading is allowed. Codex also ignores indentation; we do that only when the whole
  block is shifted consistently, and re-indent the new text the same way.
- **Grep / glob** (`OC/plugin/grep.ts`, `glob.ts`): include filter, literal flag, result limit, long lines
  previewed, a notice that says how to narrow.
- **Shell** (`OC/plugin/shell.ts`, `CL/bash-tools.schemas.ts`): command, workdir, timeout (default 2 min,
  max 10), background; the full output goes to a file that is named. OpenCode and OpenClaw move a command to
  the background at its timeout; not copied (our sandbox kills the process tree at the limit).
- **Write** (`OC/plugin/write.ts`, `CL/sessions/tools/write.ts`): create or overwrite with parents, and send
  the model to edit for partial changes. We keep the `overwrite` flag and its question.

## open, desktop, browser as built

- **open**: address, path, then apps by exact name or id, by kind (the user's default browser, editor...), by words;
  settings panels; then files by name in the home folder. A running app is raised instead of started again.
  Chromium and Electron apps are started with `--force-renderer-accessibility`.
- **desktop**: (a) AT-SPI controls, (b) the program's GTK actions and media player methods, numbered in the same list,
  (c) a picture of the one window and clicks or keys at a place in it. The X server is held from the focus check to the
  last key, so they cannot land elsewhere. Needs X11 or Xwayland for (c) and for key combinations.
- **browser**: one tool, two browsers that are never mixed: headless for the project and localhost, visible for the web.

Not done in this step: the coding run still uses the old tools; `git_status`, `git_diff` and `run_check`
stay separate (plan mode, `ask` and subagents have no shell).

Output limit as built: 2,000 lines or 50 KB is the ceiling; the chat loop still lowers it to 8,000 bytes a
result (16 KB for shell), so a task does not cost more tokens than before.
