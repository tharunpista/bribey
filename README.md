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

## Interactive session

| Command | What it does |
|---|---|
| `/connect` | Adds or signs in a model. |
| `/model` (or `/models`) | Lists the models and picks one by number or name. |
| `/mode` | Shows or sets the permission mode. Shift+Tab cycles modes. |
| `/project PATH` | Sets the folder `/task` works in. |
| `/check ARGV` | Sets the command that verifies a task. |
| `/task TEXT` | Runs a coding task and reviews the diff before applying. |
| `/undo RUN_ID` | Restores the files an applied task replaced. |
| `/memory` | Lists what Bribey has saved across chats. |
| `/resume` | Reopens a saved conversation. |
| `/copy` | Copies the whole conversation to the clipboard. |
| `/clear` | Starts a new conversation. |
| `/help`, `/exit` | Lists commands; quits. |

Esc cancels the current answer or a running check.

## Tools the model can call

Shared by chat and coding runs (the names are the same in both):

`read`, `list`, `glob`, `grep`, `find_symbol`, `find_references`, `edit`, `multi_edit`, `write`, `shell`, `shell_output`, `shell_stop`, `fetch`, `web_search`, `git_status`, `git_diff`, `run_check`, `todo`, `ask_user`, `memory`, `tool_search`, `enter_plan_mode`, `exit_plan_mode`, `task`.

Coding runs do not offer `shell`, `fetch` or `web_search`, so a command cannot read the task's protected files. `finish` is coding-run only. `enter_plan_mode`, `exit_plan_mode` and `task` are chat only.

In plan mode only `read`, `list`, `glob`, `grep`, `find_symbol`, `find_references`, `git_status`, `git_diff`, `todo`, `tool_search` and `exit_plan_mode` work, whatever the rules allow. Leaving takes `/mode` or your yes. `task` runs a read-only subagent (8 tool steps by default, at most 12) and returns only its answer, at most 4000 bytes.

## Permissions

Modes:

- `ask` (default): reads and searches run freely; edits, writes, shell and fetch ask first.
- `accept-edits`: edits inside the project run without a question; shell and fetch still ask.
- `plan`: reads and searches only.
- `dont-ask`: anything that would ask is refused instead.

A rules file lets you allow or deny specific actions and commands: `~/.config/bribey/permissions.toml` for you, and `<project>/.bribey/permissions.toml` for a project. Deny beats ask beats allow. Protected paths (`.git`, `.bribey`, secret-looking names, anything outside the project) are always denied.

Every decision is written to `audit.log` with the action, target and reason, never file contents.

Test files are protected separately: a change to one needs its own approval, and checks run against the original tests.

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
- Notes the model saves through the `memory` tool are kept in `~/.config/bribey/memory/`. `/memory` lists them. Secret-looking text is refused.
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
