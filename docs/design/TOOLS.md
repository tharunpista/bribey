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
| find | glob, find_symbol, find_references, home search, passages by meaning |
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

Not done yet: the coding run still uses the old file tools, `finish` and its own parallel `task`
(`subagents.rs`), until the loops are merged. `find_symbol`, `find_references`, `git_status`, `git_diff` and
`run_check` still answer, but are offered only where there is no shell (plan mode, `ask`, helpers). `memory` is
still a tool: nothing else writes a note when the user says "remember this".

`web` without a configured endpoint uses Parallel's keyless MCP search (`search.parallel.ai`), as OpenCode does;
it returns passages and dates, so no page is fetched. A `[search]` table that is set but broken is an error, never
a reason to send the query to the public service.

Sending every tool costs more than deferral did: a plain message went from about 6.0 to 10.0 KB of schemas, 3.1 KB
of it `open`, `desktop` and `browser_*`, before those three were rebuilt.

## open, desktop, browser as built

- **open**: address, path, then apps by exact name or id, by kind (the user's default browser, editor...), by words;
  settings panels; then files by name in the home folder. A running app is raised instead of started again.
  Chromium and Electron apps are started with `--force-renderer-accessibility`.
- **desktop**: (a) AT-SPI controls, (b) the program's GTK actions and media player methods, numbered in the same list,
  (c) a picture of the one window and clicks or keys at a place in it. The X server is held from the focus check to the
  last key, so they cannot land elsewhere. Needs X11 or Xwayland for (c) and for key combinations.
- **browser**: one tool, two browsers that are never mixed: headless for the project and localhost, visible for the web.

Output limit as built: 2,000 lines or 50 KB is the ceiling; the chat loop still lowers it to 8,000 bytes a
result (16 KB for shell). The "tokens no higher" criterion is NOT met as measured: on qwen4-local, the same
`memory` task took 4734 input tokens against 3982 on the installed build (first reply 1584 against 1338,
longer descriptions and schemas). Not re-measured since native Qwen calls were merged.

## Search by meaning (2027-01-02)

After Anthropic's Contextual Retrieval, for documents only; code stays with find, grep and read. `find` with
`meaning: true` splits the project's documents, the notes and lessons this route may see, and web pages read before
into passages, puts the title and headings in front of each, ranks them by BM25 and by EmbeddingGemma 2 in-process, and
merges the rankings with the weights of Anthropic's cookbook (0.2 and 0.8, divided by rank). A `find` by words that
names no file clearly adds the best three passages by itself: in three chats Sonnet 5.5 never set the flag, and once it
then said the notes did not cover what they did.

Measured with `cargo test -p bribey-harness --lib recall -- --ignored --nocapture` (30 documents, 63 passages):

| Recall@5 | keywords | embeddings | combined |
|---|---|---|---|
| 25 reworded questions | 5 | 25 | 25 |
| 5 names and codes | 5 | 4 | 5 |
| 15 held out | 11 | 15 | 15 |

The first version merged with equal weights and got 18 of 25; the held-out questions were written before the change.
The index (`index/` in the settings folder) holds vectors only, under the hash of each passage; the text is read from
the files each time. Web text is kept too, in `web/` there: the `web` tool calls
`ChatTools::keep_web(url, title, passages)` with the passages it showed the model (not whole pages). Up to 500 entries or
1 MB per project, oldest dropped. Each is always shown with the day it was read, and after 30 days with "may be
outdated, check again". It counts as a web page read now, so a memory change after it needs the user's yes, and a
helper never gets it. One search spends at most 20 s on new passages (5 s when added to a search by words) and says how
many are left. Lessons put in front of a message are matched by keyword only, so a chat does not load the model for it.
