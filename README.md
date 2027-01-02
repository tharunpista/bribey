# Bribey

A terminal coding agent written in Rust. It talks to the models you choose, reads and edits files in a project folder, runs checks, and shows you a reviewed patch before anything changes on disk.

## Goal

Give a developer a coding agent that is:

- **Safe by default.** Every action goes through a permission check. Nothing writes to your project until you approve it, and checks run in a sandbox where one exists.
- **Cheap to run.** Bribey keeps requests inside the model's context window, logs what it spends, and estimates cost per run.
- **Model-neutral.** Cloud models (API keys or a signed-in vendor CLI) and local models (GGUF, Ollama, LM Studio) use the same tools.
- **Private.** API keys live in an encrypted vault. Bribey does not send your files anywhere except to the model you chose for that request.

## Status

| Area | Linux | Windows | macOS |
|---|---|---|---|
| Builds (`cargo build`) | Tested | Compile check only | Compile check only (C code not compiled) |
| Unit and integration tests | 360 pass (`cargo test --workspace`) | Not run | Not run |
| Shell and checks in a sandbox | Yes (Landlock and seccomp) | No sandbox: refused (shell has an opt-in, below) | Refused: no sandbox yet |
| Background shell jobs | Yes | Refused unless opted in (not run on Windows) | Refused |
| Installer | Not built | Not built | Not built |
| CI | Workflow written (`.github/workflows/ci.yml`), not yet run on GitHub | | |

Only the Linux column has been tested. Everything else is work in progress.

## Stack

- **Language:** Rust (edition 2024), one workspace of five crates.
- **Terminal UI:** ratatui and crossterm.
- **HTTP:** ureq with rustls.
- **Local models:** llama.cpp, built from source in `bribey-providers/native`, loaded in-process for GGUF files.
- **Sandbox:** Landlock (file access) and seccomp (network sockets), called through libc. Linux only.
- **Key vault:** Argon2id for the passphrase and AES-256-GCM for the vault file.
- **Checks and tests:** cargo test and clippy with warnings as errors.

## Crates

| Crate | Purpose |
|---|---|
| `bribey-core` | The agent loop, limits, outcomes and the model trait. |
| `bribey-harness` | Tools, permissions, the staged coding run, checks, apply and undo, the sandbox, memory and cost. |
| `bribey-providers` | Model routes and wires (OpenAI-style, Anthropic, claude CLI, Codex CLI, generic CLI, GGUF), key lookup, catalog. |
| `bribey-vault` | Encrypted key storage. |
| `bribey-cli` | The `bribey` binary: the terminal UI, commands and sessions. |

## Install

Linux and macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/tharunpista/bribey/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/tharunpista/bribey/main/install.ps1 | iex
```

The installer downloads the binary from the latest GitHub release, checks it against `SHA256SUMS`, installs it to `~/.local/bin` (Windows: `%LOCALAPPDATA%\bribey\bin`) and adds that folder to your PATH if needed. It works once a release has been published. The Windows and macOS installers have not been tested yet.

## Build

Requires a Rust toolchain (rustup, stable).

```sh
cargo build --release -p bribey-cli
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets -- -D warnings
```

Install the binary into your cargo bin folder:

```sh
cargo install --path bribey-cli --locked
bribey --version
```

There is no single-line installer yet.

## Quick start

```sh
bribey setup              # guided model setup
bribey doctor             # checks the environment and the sandbox state
bribey                    # opens the interactive session
```

In the session, `/connect` adds a model, `/model` picks one, and `/help` lists every command.

## Commands

| Command | What it does |
|---|---|
| `bribey` | Opens the interactive session. |
| `bribey chat [--provider NAME]` | Same session, starting on a named route. |
| `bribey ask [--provider NAME] TEXT` | Sends one question and prints the answer. It can read and search files in the current folder, but not change them; run it from a project folder. |
| `bribey run --workspace DIR --goal TEXT --check 'CMD ARGS' --allow PATH [...]` | Runs a coding task in a staged copy, then shows a reviewable patch. |
| `bribey undo RUN_ID` | Restores the files an applied run replaced. |
| `bribey models` | Lists the models and routes on this machine and their state. |
| `bribey login NAME` | Signs a route in through its vendor CLI. |
| `bribey setup` | Guided model setup. |
| `bribey key set NAME` / `key list` / `key remove NAME` | Manages API keys in the encrypted vault. |
| `bribey doctor` | Checks the environment, including the sandbox state. |
| `bribey stats [--ledger FILE]` | Shows usage from the run ledger. |

`bribey run` options: `--protect PATH`, `--apply`, `--allow-new-files`, `--allow-read DIR` (repeatable; read, list, grep and glob may open it, nothing may change it), `--allow-delete`, `--max-steps N`, `--token-budget N`, `--time-limit SECONDS`, `--patch FILE`, `--skills DIR`, `--provider NAME`, `--require-sandbox`, `--allow-unsandboxed-checks`. Repeat `--check` and `--allow` as needed.

`--check` splits its value on spaces. There is no shell, so quotes and pipes are not interpreted.

## Continuing a staged edit

Add `--checkpoint NAME` to a CLI run. Repeat the same command to restore its staged edits under current permissions and continue with fresh model context and budgets.

```sh
bribey run --workspace ./demo --goal 'Update the greeting' --allow src/main.rs --check 'cargo test' --checkpoint greeting
```

The checkpoint binds the project path, source snapshot, goal, provider name and task contract. A mismatch stops restoration. Choose another name to start fresh. Checks run again before success. Restoring edits can run configured post-edit linters. The journal excludes model history, shell jobs and approvals. Runs with hooks, plugins or `--apply` cannot use checkpoints.

The private file `BRIBEY_HOME/checkpoints/edit-NAME.json` contains edit arguments including source text, up to 16 MiB. It remains after completion. Remove that file when the run is finished and the data is no longer needed.

## Interactive session

Type the task in plain words. Bribey does it with its tools, asks in the chat (`y` or no) when the mode needs it, runs the project's own tests after it changes files and says whether they passed.

| Command | What it does |
|---|---|
| `/model` | Lists the models and picks one by number or name. |
| `/connect` | Adds or signs in a model. |
| `/project PATH` | Selects the folder Bribey works in. |
| `/mode` | Shows or sets the permission mode. Shift+Tab cycles modes, also during a turn. |
| `/undo` | Reverses the file changes of the last turn that changed files. |
| `/resume` | Reopens a saved conversation. |
| `/copy` | Copies the whole conversation to the clipboard. |
| `/clear` | Starts a new conversation. |
| `/help` | Lists commands. Ctrl-C quits. |

Agents can use `glob` with `{"pattern":"*","focus":"login form"}` to rank matching filenames and directories.

Esc cancels the current answer or a running check.

The model opens apps, web addresses, files and folders with `open`, reads and operates app windows with `desktop` (Linux, through accessibility), and uses websites with `browser_web`, a visible browser with its own profile in Bribey's settings folder. All three work outside the command sandbox and are off in plan mode. In dont-ask mode they run without a question, except to start that browser, to open files that can run code, and for controls such as Send, Pay or Delete.

## Tools the model can call

Chat tools depend on mode and configuration.

`read`, `list`, `glob`, `grep`, `find_symbol`, `find_references`, `edit`, `multi_edit`, `write`, `shell`, `shell_output`, `shell_stop`, `fetch`, `web_search`, `web_read`, `deep_research`, `git_status`, `git_diff`, `run_check`, `todo`, `ask_user`, `memory`, `tool_search`, `enter_plan_mode`, `exit_plan_mode`, `task`.

Coding runs do not offer `shell`, `fetch`, `web_search`, `web_read` or `deep_research`, so a command cannot read the task's protected files. `finish` is coding-run only. `enter_plan_mode`, `exit_plan_mode` and `task` are chat only.

In plan mode only `read`, `list`, `glob`, `grep`, `find_symbol`, `find_references`, `git_status`, `git_diff`, `todo`, `tool_search` and `exit_plan_mode` work, whatever the rules allow. Leaving takes `/mode` or your yes. `task` runs a read-only subagent (8 tool steps by default, at most 12) and returns only its answer, at most 4000 bytes.

## Permissions

Modes:

- `ask` (default): reads and searches run freely; edits, writes, shell and fetch ask first.
- `accept-edits`: edits inside the project run without a question; shell and fetch still ask.
- `plan`: reads and searches only.
- `dont-ask`: automatically allow routine actions, including edits, overwrites, web searches and verified code-only task application. Explicit deny and ask rules still apply. Downloads, URL launches, memory deletions and recognized destructive commands require confirmation. Staged deletions still require the deletion flag and approval.

Mode aliases are `default`, `acceptEdits` and `bypassPermissions` for `ask`, `accept-edits` and `dont-ask` respectively. Bribey’s dont-ask is a custom allow-by-default mode.

On Linux, automatically permitted foreground and background shell commands cannot unlink files or remove directories in the project. Commands that need removal for temporary files or renaming can fail. This guard does not prevent overwriting data. Scripts launched through a shell, plugins and shell commands on other platforms still ask. Desktop apps have their own permissions after launch.

A rules file lets you allow or deny specific actions and commands: `~/.config/bribey/permissions.toml` for you, and `<project>/.bribey/permissions.toml` for a project. Deny beats ask beats allow. Protected paths (`.git`, `.bribey`, secret-looking names, anything outside the project) are always denied.

Every decision is written to `audit.log` with the action, target and reason, never file contents.

Staged test changes need separate approval. Direct chat edits to tests ask except in `dont-ask` mode.

## Sandbox

- **Linux:** shell commands and checks run with Landlock (file access limited to the project and a scratch folder) and seccomp (no network sockets except local ones). `bribey doctor` reports the mode.
- **Windows:** no sandbox exists. Shell commands are refused unless `settings.toml` in your settings folder (`%APPDATA%\bribey`, or `BRIBEY_HOME`) has the line `windows_shell = "job-object"`. The shell then runs in a Job Object with **no file or network confinement**: it can read any file you can. Every command is asked about, allow rules included. Not yet run on Windows.
- **No sandbox:** checks are refused with a message. Checks can be run without a sandbox only with `--allow-unsandboxed-checks`, which records that in the run.
- `--require-sandbox` refuses to run checks when no sandbox is available.

Checks run code the model may have edited. Treat an untrusted repository as untrusted code.

## Keys and privacy

API keys are entered with `bribey key set NAME` (hidden prompt) and stored encrypted in `~/.config/bribey/credentials.vault`. The passphrase comes from the `BRIBEY_VAULT_PASSPHRASE` environment variable if set, otherwise from a hidden prompt. Anything that can read your environment can read that variable, so prefer the prompt.

Bribey never prints keys, puts them in error text, or passes them as command-line arguments.

## Memory and context

- Instruction files: `~/.config/bribey/BRIBEY.md` (yours), and `BRIBEY.md` or `AGENTS.md` in the project, loaded at the start and reloaded after compaction.
- Notes the model saves through the `memory` tool are kept in `~/.config/bribey/memory/`. Secret-looking text is refused.
- When a conversation nears the model's context limit, older tool output is cut first, then older turns are summarised. Each compaction is logged without message text.

## Cost

Each model call's reported token counts are priced from the public list prices (dated in `bribey-harness/src/cost.rs`). Local models show no charge. Unknown models show `unknown` rather than a guess. Calls that report no usage are counted as unreported.

## Files Bribey writes

- `runs/` in the directory where you run a task: the run ledger, saved patches and candidate copies.
- `~/.config/bribey/` (Linux and macOS) or `%APPDATA%\bribey` (Windows): providers, vault, sessions, memory, audit log, saved tool output.

## Repository layout

```
bribey-cli/        the bribey binary
bribey-core/       agent loop, limits, outcomes
bribey-harness/    tools, permissions, runs, checks, sandbox, memory, cost
bribey-providers/  model routes, catalog, local model runtime
bribey-vault/      encrypted key storage
skills/         task skills (TOML), loaded by `bribey run --skills`
library/        reference material (Python tooling)
HARNESS-MASTER.md   the design plan and its status
BRIBEY-GAPS.md      the list of what is not built yet
```

## Known limits

- Windows and macOS are not tested and have no installer. Windows has no sandbox.
- Local models (GGUF, in-process) do not yet use the tool format reliably; the cloud routes do.
- Chat keeps each tool result under 1,200 tokens.
- Esc cancels a model answer or a running check; Ctrl-C handling has not been tested in a live terminal.

## License

The root `LICENSE` file is the **PolyForm Noncommercial License 1.0.0**. It permits non-commercial use, modification and sharing, and not commercial use.

`bribey-vault/Cargo.toml` declares **Apache-2.0** and ships `bribey-vault/LICENSE-APACHE`. That conflicts with the root license for that crate.

The project license is not settled. Until it is, treat the whole repository under the root PolyForm Noncommercial terms, and do not rely on the Apache declaration in `bribey-vault`.

## Contributing

This is a personal project. Issues and pull requests are not being accepted yet.

## CEO workflow

Run these from a project with the new binary on your path. A Rust profile uses Cargo tests. The web and review templates use npm test and Cargo Clippy respectively. Inspect the generated TOML before assigning work.

```sh
bribey ceo --create rust backend
bribey ceo --brief "fix the search timeout"
bribey ceo --local "fix the search timeout"
bribey ceo --status
bribey ceo --learn
```

The preview uses project markers and a fixed checklist. A real task uses the planner to write a specific goal, select an eligible specialist and assign a temporary copy of its role to the worker model. Its allowed tools, skills, cost limit and acceptance checks come from the profile. The copy expires when the run returns. The CEO produces a patch for review. Local execution requires a configured in-process GGUF model. Without `--local` the lead can be a paid provider and see the task and project context.

Learning runs at the end of staged runs and CEO attempts. There is no polling timer. Project-specific markers record recognized diagnostics and verified language categories once. The prompts use fixed guidance. Raw output never becomes a reusable instruction. Named checkpoints skip injecting changing observations to keep replay stable.

The CEO records a project-scoped request digest in new work events. Older logs can contain plaintext. Digests are not encryption. Specialist performance is shared across projects in a settings folder. A distinct task outcome counts once. Three consecutive distinct qualifying failures retire a role generation. The CEO reconstructs its successor from history, inheriting checks, permissions and approved skills. No user profile is deleted.

Use `bribey ceo --status` to inspect the active team and project lessons. `--learn` rebuilds missing strategy drafts. Review each draft in company/library and use `bribey ceo --approve-skill NAME REVIEWER` before adding it to a profile. No service automatically approves drafts or runs online research.

### Relationship search and deep research

Ask “Who calls alpha?” and use `find_references` with `{"name":"alpha","relationships":true}` for labeled locations. For caller searches, use `{"name":"alpha","calls_only":true}` to filter before the result limit. This recognizes direct calls and JavaScript optional calls. Aliases, generic calls and dynamic dispatch can be missed. Rust, Python and JS/TS scanners recognize lexical definitions and possible calls. Test labels come from file paths. Same-name symbols may belong to different scopes.

In interactive chat, “deep research”, “deep search”, “compare sources” or “fact check” enables up to two review prompts when web_read is offered. Supply HTTPS pages or configure search. Explicit offline and repository requests skip this workflow. Review counts distinct question strings and page URLs with passages, then matches angle-bracket citations against those pages. The answer includes the matched source list. This does not verify semantic support, independence or freshness. The evidence map lasts one turn.

Run the scripted native and text route checks with `cargo test -p bribey-cli --bin bribey agent::`.

### Calling search and delegation tools

Native models call the named function with its arguments. Text models send one JSON object per call as shown below. If a schema is missing, tool_search loads it for the next step.

```jsonl
{"tool":"find_references","args":{"name":"alpha","path":"src","calls_only":true}}
{"tool":"find_symbol","args":{"name":"alpha","path":"src/a.rs"}}
{"tool":"grep","args":{"pattern":"alpha(","literal":true,"context":2}}
{"tool":"glob","args":{"pattern":"**/*.rs","here":true,"preview":false}}
{"tool":"tool_search","args":{"query":"who calls this function"}}
{"tool":"web_search","args":{"query":"Rust socket timeout","max_results":5}}
{"tool":"web_read","args":{"question":"What is the socket timeout?","urls":["https://doc.rust-lang.org/std/net/struct.TcpStream.html"]}}
{"tool":"deep_research","args":{"question":"What is the socket timeout default?","follow_up":"What happens with a zero timeout?"}}
{"tool":"task","args":{"prompt":"Locate the timeout implementation","cite_files":true,"max_steps":5}}
```

Web search requires an HTTPS endpoint in the providers file under `[search]` with `url` and optional `key_env`. Both reading tools accept explicit HTTPS URLs without a search endpoint. Deep research checks each question separately using the same supplied URLs if present. The model synthesizes the passages. Delegated file citations need independent review.

### Offline research and device selection

Run `bribey doctor` to see search configuration and provider readiness. To use saved public pages, set `BRIBEY_WEB_ARCHIVE` to an absolute path to a JSON array (maximum 8 MiB). For example:

```json
[{"url":"https://example.org/guide","title":"Guide","content":"Saved text of the guide."}]
```

Use `BRIBEY_WEB_ARCHIVE=/absolute/path/pages.json bribey chat --provider NAME` with a working route. The three research tools use only saved pages in this mode. Other tools and remote model providers may still use the network. Saved material may be sent to the model after authorization. Unset the variable for live search.

The built-in qwen4-local profile requires GPU offload. In a GGUF provider entry, `n_gpu_layers = -2` requires some GPU placement, `-1` fits available VRAM with CPU fallback, and `0` requests CPU. Partial placement can still use system memory and CPU. A detected device does not guarantee enough free memory.

Run `python3 scripts/research_smoke.py` after building the debug CLI to exercise Qwen4 against Python's installed socket and subprocess docstrings. The URLs identify the corresponding library documentation. No pages are downloaded. The test checks the execution log, source list and expected answer terms. Use `--cpu` only to run with a temporary CPU profile.
