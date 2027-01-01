# Bribey harness: master plan

Scope: the harness is the body. Any model (the brain) plugs into it. Until the body works, a stronger brain does not help. This file replaces `BRIBEY-MASTER.md` as the single plan.

Status key: **DONE** built and tested · **PARTIAL** some code, not complete · **OPEN** not built.
Evidence for each status is in the repo (``), tests in `cargo test --workspace`, and benchmark results in `bench/results/` and `bench30/results/`.

## Build order (body first)

1. **Provider identity and token accounting.** Every call shows the real model, access kind, and token source. Cache reads are separate. Unknown is never shown as zero.
2. **Login and onboarding.** `bribey setup` shows each route, its sign-in state, its models, and the next step.
3. **Interactive shell.** History, slash commands, and a status line with provider, model, and session tokens.
4. **Tool surface and work loop.** Read, locate, edit, check, with fixed argv only. Native tool calls where the provider supports them.
5. **Verification.** Hidden checks, fresh-copy verification, zero-test rejection, rollback.
6. **Benchmark.** Same tasks, same checks, every attempt in one ledger, for Bribey and for other agents.
7. **Platforms, installer, remote.** Only after 1 to 6 are stable.

## 1. Product boundary and runtime

| Item | Status | Notes |
|---|---|---|
| Single binary `bribey` | PARTIAL | Rust workspace builds. No installer. |
| Terminal commands: models, ask, chat, run, doctor, stats, setup | PARTIAL | `chat` is a line loop, not a shell. |
| Interactive shell (history, slash commands, status line) | OPEN | |
| One-shot task entry with plain-language goal | PARTIAL | Needs `--goal`, `--check`, `--allow` flags. |
| Plan and review modes | OPEN | |
| Diagnostics (`doctor`) | PARTIAL | Checks tools, providers, local reach, skills, ledger. |
| IDE integration, phone, headless service | OPEN | Headless `run` works. |
| Source visibility (what the harness can read, write, run) | PARTIAL | Path rules and allowlists exist; not shown to the user. |
| Installation, upgrades | OPEN | |
| macOS, Linux, Windows | PARTIAL (Linux only) | Built and tested on Linux only. |
| Version evidence (`--version` with build info) | PARTIAL | Crate version only. |

## 2. Providers, models, tokens

| Item | Status | Notes |
|---|---|---|
| Access kinds: API key, subscription CLI, local server | PARTIAL | Three kinds. Each run records an `identity` block. |
| Distinguish API from subscription in every output | PARTIAL | Shown per call in chat and per run in the summary. |
| Show the local model actually loaded | PARTIAL | Chat and `setup` ask the server (llama-server `/v1/models`). |
| Login onboarding and models after sign-in | PARTIAL | Providers come from `bribey-providers/src/catalog.toml` plus the user's `~/.config/bribey/providers.toml`. `setup` probes all routes concurrently (10 s timeout each), shows state, models and next step, and lists GGUF model files on disk. `login NAME` runs the vendor sign-in for claude and codex. Gemini's personal sign-in is refused by Google, so that route is unverified. Kimi's flags are not confirmed. |
| Tokens per call, per session, per task, with source | PARTIAL | Chat shows per-reply and session totals. Runs record fresh, cached, output. CLI routes do not report output or cache separately. |
| "Not reported" shown as unknown, never zero | DONE | Chat totals count unreported replies separately. |
| Cost in dollars per run | OPEN | Claude CLI reports `total_cost_usd`; not captured. |
| Cloud providers beyond OpenAI and Anthropic (Bedrock, Azure, Google) | OPEN | |
| Seamless switching between models between tasks | PARTIAL | `/use` in chat refuses a route that is not ready and keeps the current one. Not yet tested as a live mid-chat switch to a CLI route. |
| Model discovery and fallback | OPEN | |
| Protocol contract tests per provider (streaming, tool use, usage fields) | OPEN | Anthropic path tested only against the local server's Anthropic-format endpoint. |
| Reasoning effort control | OPEN | |
| Output budget per provider and per task | PARTIAL | Per-call output limit only. |
| Error taxonomy with retries | OPEN | |

## 3. Tools and the work loop

| Item | Status | Notes |
|---|---|---|
| Read, search, edit, run check (argv only, no shell) | DONE | Four tools. |
| Native tool calling (OpenAI and Anthropic formats) | PARTIAL | Tested with the local server. Not tested against Anthropic's API. |
| Subscription CLI routes (text path) | PARTIAL | No tool schema accepted by the CLIs. Text replies only. |
| Locate symbols, outlines, references | OPEN | |
| Terminal commands beyond the checks | OPEN | Deliberately not offered. |
| Web search, deep research | OPEN | |
| Images and browser | OPEN | |
| Output artifacts (patch, report) | PARTIAL | Edits apply to the workspace; no patch export. |
| Classification (small fix, larger task, question) | OPEN | |
| Questions back to the user | OPEN | |
| Delegation to sub-agents | OPEN | |
| Repair after failed checks | PARTIAL | Model sees failure and retries within the step budget. |
| Cancellation (Ctrl-C) | OPEN | |
| Context budget (compaction of old tool results) | PARTIAL | Newest results kept; older cut to a size. Full history kept in the ledger. |

## 4. Verification and safety

| Item | Status | Notes |
|---|---|---|
| Independent check decides DONE | DONE | Zero-test runs are rejected. |
| Hidden checks | OPEN | The agent can see the check it is graded on. |
| Fresh-copy verification | OPEN | |
| Rollback on failure | DONE | All-or-nothing apply with rollback. |
| Concurrent edits (conflict detection) | PARTIAL | Detected at apply time. |
| Deletion needs a flag and a human yes | PARTIAL | Rule built; no delete tool exists. |
| Command approval (fixed argv, no shell) | PARTIAL | No per-command prompt. |
| Secrets: file-name rules | PARTIAL | Child processes inherit the full environment. |
| Read and write boundaries | PARTIAL | Path rules only. |
| Network egress deny | OPEN | |
| Extension trust (skills, plugins) | OPEN | |
| Isolation: Linux, macOS, Windows | OPEN | |
| Audit trail | PARTIAL | Ledger lines per run with timings. |
| Retention and deletion of logs | OPEN | |
| Role separation (who may approve what) | OPEN | |
| Recovery after a crash mid-task | OPEN | |

## 5. State, memory, context

| Item | Status | Notes |
|---|---|---|
| Long history compaction | DONE (chat only) | Stub old tool output, then model summary, last 6 messages verbatim (`context.rs`). |
| Duplicate read handling | OPEN | |
| Task IDs, switching, resume | OPEN | |
| Personal preferences | DONE | The model saves notes with the `memory` tool; the user edits the files. No `/remember` or `/forget`. |
| Repository rules (project instructions file) | DONE | `BRIBEY.md` in the Bribey home (user), then `BRIBEY.md` / `AGENTS.md` (project). |
| Knowledge retrieval across tasks | PARTIAL | Memory index in the prompt, notes read on demand. No search of old chats, no embeddings. `/task` runs do not use it. |
| Index freshness | OPEN | |
| Prompt construction with caching | OPEN | |
| Reading cost controls | OPEN | |

### Instructions, memory, compaction (`context.rs`, `memory.rs`)

- Instruction files: user, then project; 25 KB together, less on small models. Read from disk every turn and again after a compaction.
- Auto memory: `$BRIBEY_HOME/memory/MEMORY.md` (index, first 200 lines or 25 KB loaded) and one file per note (`name`, `description`, `type`). Files 0600, folder 0700, atomic writes.
- The `memory` tool (read, save, update, delete) is the only writer besides the user. No phrase rules and no extraction after answers.
- Guards: secret scan before writing and on index lines loaded; notes from local routes never go to a cloud route; after a web fetch in the same turn a memory change needs a yes; audit lines hold ids and reasons only.
- `/memory` shows the index, read-only. The note files are the source: remove a note by deleting its file.
- Compaction starts at `BRIBEY_COMPACT_AT` (0.1 to 0.8, default 0.8) of the route budget. (1) tool outputs older than the last 6 messages become stubs; (2) a model summary (goal, decisions, files touched, open tasks, errors) replaces older turns; the first request and last 6 messages stay verbatim. Without a model the earlier summary stays. One transcript line and one audit line, counts only.
- No memory tool in one-shot or piped chat. `/task` runs do not load the user file or memory.
- Not checked: whether real models save the right things, real summary quality, token savings on a real run.

## 6. Skills, plugins, extensions

| Item | Status | Notes |
|---|---|---|
| Skill format (TOML, triggers, guidance) | PARTIAL | Two seed skills. No permitted-action list. |
| Plugins, install, update, pin | OPEN | |
| Lifecycle hooks | OPEN | |
| MCP client and server | OPEN | Server exists only in the old Python tree. |
| GitHub workflows | OPEN | |
| Learning from runs | OPEN | |

## 7. Evidence and benchmark

| Item | Status | Notes |
|---|---|---|
| Fixture tasks | PARTIAL | 3 in `fixtures`, 1 locate task. |
| 30-task generated set | PARTIAL | `bench30/`: generated, validated (reference passes, start fails). Bribey 30/30 on one run. Not frozen, not run with other agents. |
| Repeated runs | PARTIAL | 3 runs for most routes; 1 for subscription CLI routes. |
| Claude Code and Codex in the same ledger | OPEN | |
| Paired comparison, same model (local) | PARTIAL | Bribey vs Claude Code on Inkling-2-Mini, 2 fixtures. |
| Adapter as controlled change (reasoning on/off, raw vs JSON) | OPEN | |
| Clean-machine smoke test | OPEN | |

## 8. Operation: service, remote, phone

| Item | Status | Notes |
|---|---|---|
| Headless run | DONE | `bribey run`. |
| Serve endpoint with token | OPEN | Python tree only. |
| Phone or browser control | OPEN | Needs an authentication design first. |
| Remote hosting, company integration | OPEN | |

## 9. Parts of the wider plan not yet built

These came from the wider list and are not part of the body yet. Each needs its own plan before work starts.

- Knowledge library: reviewed cards in `library/` (4 published). Next batch needs a source and a passing check.
- Turning guidance into executable skills; learning from runs.
- Documentation sources (Anthropic docs, CLI docs) as inputs to the library.
- Deployment and source repository workflows.
- Open-source release: needs a license choice, a fresh public repo, and a secrets scan first.

## 10. Plan for this round (secrets, terminal, voice)

Status column: TODO / DOING / DONE. Each item lists its test.

| # | Item | Status | Test |
|---|---|---|---|
| 10.1 | Secrets: Athena vault merged as `bribey-vault` (Apache-2.0 notice kept); 20 tests pass | DONE | 20 vault tests |
| 10.2 | `bribey key set/list/remove NAME`: hidden prompts, encrypted file, names-only index; checked in a PTY | DONE | PTY: no clear secret in file; list shows names |
| 10.3 | Key lookup: env var first, then unlocked vault; readiness shows where the key is | DONE | workspace tests |
| 10.4 | Passphrase vault (env or hidden prompt). OS keyring not wired yet | PARTIAL | wrong passphrase refused (test) |
| 10.5 | Mouse wheel scrolls the transcript (mouse capture on); PgUp/PgDn already there | PARTIAL | PTY: capture on, wheel input handled; scroll position not asserted |
| 10.6 | Terminal: input history with Up/Down; Ctrl-L clears screen; Esc cancels a running turn | TODO | PTY test |
| 10.7 | `/model N` loads the GGUF in-process; checked in a PTY | DONE | PTY loads and answers |
| 10.8 | Voice to text: push-to-talk key, local speech model (Qwen3-ASR GGUF on disk), text fills the prompt | PLAN | not built this round; needs an audio capture path and a model check |
| 10.9 | Study of Claude Code and Codex CLI: keys, scroll, prompt, slash commands, permission prompts | PLAN | public docs only; no copying of their code or wording |

### 10.9 What to learn from Claude Code and Codex CLI (public behaviour only)

We do not copy their source, wording or assets. We study how they behave from their public docs and from using them, then build our own.

- Keys: Enter sends; Shift-Enter or Ctrl-J adds a newline; Esc stops; Ctrl-C twice quits; Up/Down walk history; Tab completes slash commands; `!` runs a shell command.
- Scrolling: the mouse wheel scrolls the transcript while the terminal is in its alternate screen; PgUp/PgDn move a page; Shift-drag selects text when mouse capture is on.
- Prompt: a single `>` line; long input wraps; the status line shows route, model, and context use.
- Safety: tool and file actions ask for approval first; a permission mode can be changed while running.
- Keys we will add: Ctrl-R history search, Ctrl-L redraw, Esc cancel, Ctrl-V paste image (later), push-to-talk for voice.

Sources to check before building each one: the Claude Code and Codex CLI documentation pages (keyboard shortcuts and settings). Anything we cannot confirm from docs is marked unverified here.

### 10.10 Gaps from the production checklist (not built yet)

Status: all TODO unless marked. Each needs its own test before it counts as done.

| Area | What we will build | Status |
|---|---|---|
| Isolation | Runs in a sandbox with least-privilege access; disposable run folders (blocked on the AppArmor setting on this machine) | TODO |
| Reproducibility | Pinned dependencies (Cargo.lock committed); recorded configs and fixtures; immutable run metadata; fixed seeds where the model allows | PARTIAL (lockfile yes; run metadata partial) |
| Fast feedback | Cached builds, parallel runs, incremental reruns, clear pass/fail summary | PARTIAL (summary yes) |
| Observability | Structured logs, traces, timestamps, resource and cost use, a "why did this happen" view | PARTIAL (ledger and stats only) |
| Reusable cases | Fixtures, golden outputs, mocks, regression suite | PARTIAL (fixtures and bench30) |
| Artifacts | Logs, diffs, snapshots, timing traces saved per run | PARTIAL (diff patch export only) |
| Escape hatches | Manual approval gates, timeouts, retries with backoff, stop conditions, safe failure | PARTIAL (timeouts and retries on API calls) |
| Collaboration | Readable report, one-command rerun of a failed case, links from failure to evidence | TODO |
| Cost controls | Budgets, rate limits, priority for critical runs, predictable runtime | PARTIAL (token budget only) |

## 10.11 /connect menu (built; live vendor paths not verified)

Status: BUILT (bribey-cli/src/connect.rs, bribey-providers/src/probe.rs). Probe results are cached for 24 h in `probes.json`; timeouts and rate limits are probed again. Sign-ins, live model lists, live probes and downloads have not been run. Start screen: 1 Subscription, 2 API key, 3 Local. Esc cancels; typing filters; a number picks.

- Fixed first: key-shaped second arguments to `/connect` are refused; Anthropic keys go in `x-api-key`; the chosen model reaches the Claude, Codex and Antigravity CLIs; `cmd_login` scrubs the environment; `/connect` waits while an answer is pending.
- API key: provider, then hidden key prompt if none stored, then the provider's model list (`{url}/models`, first page only today), then pick. Lists may include models the key cannot use; a typed model ID is always accepted.
- Subscription: vendor, then email (stored as a label only), then the vendor's own sign-in, then the models. Only Claude, Codex and Antigravity have a sign-in path. Codex's model catalog can be read from its CLI; Antigravity's `models` output is unknown; Claude has no list command found, so aliases are offered and labelled "not checked against your plan".
- Local: GGUF files on disk (split files grouped, first shard shown), or download from Hugging Face: show repo files and sizes, a dry run, then a typed `yes`. Never a token on the command line.
- Cannot be done without the vendor CLI: listing a subscription's models. An email alone reveals nothing.
- Needs the user's account or network to verify: every sign-in, the live model lists, whether a chosen model answers, and downloads.


## 10.13 CEO agent (plan)

Status: PLAN, no code changed. Goal: one box takes a sloppy request; Bribey turns it into a checked task, runs it, judges it by checks, and keeps reviewed lessons.

**Flow:** text → plan card (rewritten goal, agent, files it may edit, checks, assumptions, at most one question) → Enter runs, Esc cancels → `run_task` → verdict → optional lesson.

### Already there (reuse, do not rebuild)

| Need | Code |
|---|---|
| Task run: stage, loop, verify, fresh-copy re-check, apply | `bribey-harness/src/run.rs:21,61,159,203` |
| Loop, repair after failed check, budgets, cancel flag | `bribey-core/src/kernel.rs:101,221`; `limits.rs:11,19` |
| Model interface and tool schema (use for the planner) | `bribey-core/src/model.rs:18,108`; `bribey-providers/src/lib.rs:609,666`; text fallback `kernel.rs:50` |
| Verdict and checks | `bribey-harness/src/verify.rs:75,125,182` |
| Versioned guidance files, trigger selection, no self-granted tools or paths | `bribey-harness/src/skills.rs:3,11,21,38`; injected `run.rs:106` |
| Event log | `bribey-harness/src/ledger.rs:24` |
| Path rules, staged copy | `bribey-harness/src/workspace.rs:30,88` |
| Keys | `bribey-vault/src/store.rs:11`; `bribey-providers/src/keys.rs:24`; data folder `keys.rs:37` |
| Cards: search, `verified_by` rule, digest-pinned review | `library/library.py:21,39`; `library/review.py:10`; `publish.py:8,25` (Python; no Rust reader; approval map is hardcoded) |

### Components and storage

Store under `keys::home()` (`~/.config/bribey/ceo/`), outside the workspace, files 0600. Agents name a route; keys stay in the vault. Users do paste keys, so every text field (request, brief, failure output, lesson, agent guidance) passes the 10.12 row 1 scanner before it is written or sent.

**Creating agents:** the `plan` output names a saved agent or defines a freelancer (name, guidance), shown on the card. The chosen agent's guidance is passed to `run_task` directly, not through `select` (which would drop it if its triggers miss the goal, `run.rs:106`). Before saving a permanent agent, show its exact text and scan it.

| Component | Does | Stores | Where |
|---|---|---|---|
| Intake (`bribey-harness/src/intake.rs`, new) | One model call with a `plan` tool; adds up to 3 card key points (small Rust search over `library.json`, installed under the data folder so it works from any project) | original text (kept verbatim), brief, user's edits | `tasks.jsonl` |
| Agent registry (reuses `skills.rs`) | Agent = skill TOML plus `route`. Freelancer: in memory for one run. Permanent: saved only after a verified success and a user yes | name, version, triggers, guidance, route | `agents/*.toml` |
| Dispatcher (`bribey-cli/src/ceo.rs`, new) | Picks agent, builds `TaskSpec`, one task at a time, Esc sets cancel | run id, agent, lesson ids | `tasks.jsonl`, `ledger.jsonl` |
| Verifier (existing) | Checks decide; user can also mark "wrong" | outcome, reason, user verdict | `ledger.jsonl` |
| Mistake memory (`bribey-harness/src/memory.rs`, new) | Candidates and approved lessons | see below | `lessons/<project-hash>/{candidates,active,retired}/` |

**Check commands are a trust boundary.** Take them from project files (Cargo.toml, pyproject, package.json) or have the user approve the exact argv. Never run model-invented argv silently. Tests stay readable but outside `allowed` (not `protected`, which blocks reading). No check: report "not verified" or offer to write a test first; never DONE.

### Mistake → lesson

1. **Capture** failed outcome, failed fresh check, a mid-run verify failure later repaired, or the user's "wrong". Missing today: `kernel` and `finished` events keep the label, not the reason (`run.rs:143,209`). Add a `verify` event in the verifier closure (`run.rs:129`) with reason, exit codes and a short output tail (through `verify::redact`, `verify.rs:109`, and the scanner), since the reason alone says only "check 1 of 2 failed"; add `reason` on `finished`. For a repaired failure, the candidate also gets the final diff.
2. **Candidate:** the model proposes one short rule plus trigger words, tied to run id and failure reason. Never enters a prompt.
3. **Review:** reject if it fails the secret scan or size cap; show the exact text and evidence; user answers y/n. Later, if failing cases are snapshotted (none are kept today): replay with and without the lesson.
4. **Active:** written as a skill TOML. One path into the prompt: the dispatcher runs `select` on the final goal, keeps at most 3, and passes only those to `run_task`, which already logs `name@version` (`run.rs:106-112`). A bad TOML fails all of `load_dir`; show that error (`run_cmd.rs:45` hides it). Keep them short: the goal is sent twice per call (`kernel.rs:138`) against a 20,000-token budget. Project-scoped by default. Cannot change tools, paths or checks.
5. **Retire:** runs record lesson ids; if tasks using one keep failing, propose retiring it (user decides).

### Build order (value first)

1. Secret scanner and private-write helper (10.12 rows 1 and 8), then the ledger `verify` event and reasons.
2. Intake, check detection, freelancer agents, plan card, `bribey do "text"`. Split `run_cmd::run` (`run_cmd.rs:31`) so it returns `TaskReport`; today it prints JSON and prompts on stdin (`:75`). Unique scratch per run (`:46` uses only the pid). Absolute skills and ledger paths (`main.rs:407`, `run_cmd.rs:67` depend on the current folder; `diagnostics.rs` reads the ledger too and must move with it). Count cargo totals: `ran_zero_tests` (`verify.rs:65`) misses "running 0 tests".
3. Create-file tool. The only write tool reads the file first (`EditTool`, `bribey-harness/src/tools.rs:128`), so "build me an app" cannot work yet. Needs 10.12 row 7 name and symlink checks.
4. Card lookup in intake.
5. Lesson capture, review and injection.
6. Saved agents.
7. TUI: plain text takes this path; lesson question inline, no new slash commands.

Deferred: parallel or multi-step dispatch. Each task applies separately, so a later failure would leave earlier steps applied.

### Offline tests (scripted model)

`rewrite_keeps_original_text`; `bad_plan_reply_runs_nothing`; `unapproved_argv_never_runs`; `no_check_is_never_done`; `zero_cargo_tests_is_rejected`; `candidate_lesson_not_in_prompt`; `approved_lesson_in_prompt_and_contract_unchanged`; `lesson_stays_in_its_project`; `secret_in_request_is_not_stored`; `secret_in_lesson_is_refused`; `chosen_agent_guidance_is_sent`; `freelancer_not_saved`; `agent_file_has_no_key_field`; `two_runs_use_separate_scratch`; `verify_failure_reason_is_logged`.

### Limits

- These tests prove plumbing, not that lessons or rewriting help. That needs `bench30` with and without, on a real model.
- With an online model, the request, file contents, cards and lessons leave this PC.
- Without a working sandbox, checks run model-edited code that could alter the store, including active lessons (see 10.12).


## 10.14 Head-to-head test (plan)

Status: PLAN, nothing run. Same model, same task, two harnesses: Sonnet in Claude Code and in Bribey (claude-cli route, tools off); Inkling-2-Mini in Claude Code through llama-server (bench/run_bench.sh already did this once) and in Bribey (in-process gguf route).

- One run per cell is a demo. Use 3 runs per cell, alternating order, before ranking.
- Task: one todo page in index.html with fixed ids, tests in tests/app.test.js that must not change, 600 s limit, a browser check outside the start folder.
- Isolation: the user's CLAUDE.md, plugins and Stop hook (which calls Opus) must be off for the Sonnet arms, or the comparison is invalid.
- Measures: fresh and cached input, output, cost where reported (null for Inkling, never 0), steps, errors, recovery, time. Score 1-100 with weights: correctness 35, completeness 20, steps 10, errors 10, recovery 10, cost 10, time 5. Failed runs are capped at 40.
- Bribey gaps found: failed-run output is deleted (bribey-harness/src/run.rs:172,220); output limit is 1,200 tokens per call and the claude route ignores it; cost is parsed but not reported; verification failures are not logged as errors; the time limit is checked only between calls; GGUF uses JSON text, not native tool calls; no browser check and no side-by-side page exists yet.
- Sonnet runs use the user's plan; they need approval.

## 10.15 Capability gap: Bribey versus Claude Code (checked 2026-01-01)

Sources: Claude Code documented tools, memory, context, sessions, permission modes and hooks (code.claude.com docs, fetched 2026-12-31); Bribey from code inventory (file:line in the audit). Status: Have = present and tested; Partial; Missing.

### Tools the model can call
| Capability | Claude Code | Bribey |
|---|---|---|
| Read files (paged, line numbers, images, PDFs, notebooks) | Have | Partial: text only, no paging past the first part in chat |
| Write new file | Have | Have (coding run only, with --allow-new-files) |
| Exact-match edit | Have | Have (coding run only) |
| Multi-edit in one call | Have | Missing |
| Shell command (sandboxed, approved) | Have | Missing (by design until sandbox is used for it) |
| Grep / glob file search | Have | Partial: literal search only |
| Symbol and reference lookup | via Grep | Partial: text heuristic |
| Web fetch | Have | Missing |
| Web search | Have | Missing |
| Task list (create, update, track) | Have | Missing |
| Subagents with their own context | Have | Missing |
| Notebook edit | Have | Missing |
| Ask the user a question mid-task | Have | Missing |
| Read-only git status and diff | via Bash | Have (coding run) |
| Run project checks | via Bash | Have (sandboxed: Landlock+seccomp) |
| Tool calls in chat | Have | Missing: chat has no tools |

### Safety and permissions
| Capability | Claude Code | Bribey |
|---|---|---|
| Permission modes (ask, accept edits, plan read-only, deny-by-default) | Have | Missing (only deletion prompt, unreachable) |
| Allow, deny and ask rules in a file | Have | Missing |
| Protected paths that rules cannot open | Have | Partial: secret names skipped |
| Sandbox for commands | Have | Have for checks; missing for shell |
| Approval before each write | Have | Missing in chat; coding run applies with --apply |
| Undo / file checkpoints | Have (rewind) | Have (run undo, /undo) |
| Hooks that run on events and can block | Have (35 events) | Missing |

### Memory and context
| Capability | Claude Code | Bribey |
|---|---|---|
| User instruction file | Have (CLAUDE.md) | Missing |
| Project instruction file, nested per folder | Have | Partial: BRIBEY.md or AGENTS.md at launch folder only |
| Auto memory written by the agent | Have | Missing |
| Skills loaded on demand | Have | Partial: trigger words, runs only |
| Auto-compaction | Have | Partial: chat only |
| /compact, /clear, /context | Have | Partial: /clear only |
| Transcript saved and resumable | Have | Partial: chat only; coding runs not resumable |
| Continue last session (--continue) | Have | Missing |
| Fork or branch a conversation | Have | Missing |

### Interface
| Capability | Claude Code | Bribey |
|---|---|---|
| Streaming output | Have | Missing |
| Mode switch key (Shift+Tab) | Have | Missing |
| Paste multi-line | Have | Have (bracketed paste, not tested in a real terminal) |
| Model switch like the CLI | Have | Have (/model, not tested live) |
| Queue messages while busy | Have | Partial |

### Where Bribey is ahead or different
Multi-provider routing with local GGUF models; a staged copy so the source is untouched until apply; fresh re-run of checks before apply; conflict detection and all-or-nothing apply; encrypted key vault. These are design choices, not features Claude Code lacks.

### Build order from this list
1. Permission modes and rule file (everything else depends on it).
2. Chat tool loop with read, search and approved edit, then shell through the sandbox.
3. Memory: user and nested project instruction files, auto memory.
4. Compaction, /compact, /context, resume and --continue.
5. Hooks, then web tools, task list, subagents, streaming, notebooks.

## Archive (moved, not deleted)

Moved out of the project to `~/Projects/Bribey-archive/`, so nothing was destroyed and each can be restored:
- `python-tree/`: the old Python harness (`ceo/`, `tests/`, `evals/`, `archive/`, root `runs/`).
- `old-docs/`: `AGENTS.md`, `DESIGN.md`, `BRIBEY-MASTER.md`, `CEO-Harness-Comparison.pdf`, `ARCHITECTURE.md`, `docs/BRIBEY-GAPS.md`.
- `rust-runs/`: the old `rust/runs/` ledger, and the old `rust/.gitignore`.
- `build-cache/`: the old `target/` build output.

Kept in the project: `library/` (knowledge base, with its own copy of the library module), `comparison/`, `bench/`, `bench30/`, `fixtures/`, `skills/`, and the Rust crates at the root.

Still open: git state. `agents/`, `checks/`, `lessons.md`, `preferences.md` are staged for deletion on `ceo-v2`, and some folders are untracked. These were not touched.

## Current session log

- Chat shows the loaded local model name and per-reply and session token totals.
- `/use` refuses unready routes without changing the current one.
- `bribey setup` shows sign-in state and models per route.
- 67 Rust tests pass. Clippy is clean.
- Project folder renamed to `Bribey/`.
- Secrets gap found: API keys were read from the environment only; no encrypted store existed. Plan 10.1–10.4 adds Athena's vault.
- Terminal gap found: mouse wheel did nothing; plan 10.5 adds it.
- Session: vault merged from Athena (bribey-vault), `bribey key` added, Qwen 4 loads in-process, `/model` lists and loads GGUF files, mouse wheel added. Workspace tests and clippy are clean (see the run output in the session).
- Known, not fixed: `/model` list shows duplicate files and projector/speech models; the Qwen 4 reply includes its reasoning sentence before the answer.
- Mouse capture stops terminal text selection; Shift-drag selects (the usual terminal behaviour), to confirm on your terminal.
- Security review (ECC security-reviewer) fixed: errors redact sent keys; no HTTP redirects (a key is never resent to another host); child processes get the passphrase and API-key variables removed; keys are trimmed and must be printable; `/connect NAME <key>` is refused; passphrase minimum 8 on every path; process marked non-dumpable on Linux; `key set`/`remove` reload the key in-process.
- Interface review (ECC rust-reviewer) fixed: session-changing commands wait while an answer is pending; each answer is stored with its own question; a failed answer empties the queue; each Codex call uses its own answer folder.
- Still open from the reviews: Ctrl-C during a vendor sign-in while raw mode is off; a panic leaves raw mode on (needs a guard); scroll counts unwrapped lines; no bracketed paste; `/resume` keeps the current route; env passphrase still readable by the same user (documented, not removed); keys.txt and sessions written without an explicit 0600 mode; key set/remove load and save not under one lock; secret copies not zeroized everywhere.
- Not verified: any interactive run with real vendor accounts; the subscription sign-in; the voice path (a build agent was still working when this was written).
- Voice (10.8) status: in-process speech-to-text works through libmtmd with Qwen3-ASR on the CPU, no server (bribey-providers/src/asr.rs, native/bribey_asr.c). Tested on synthetic speech: one word wrong on a short clip; a 1-sample clip crashed the library (now padded to 100 ms); long clips lose sentences; the limit is about 4 minutes (estimated, not measured). NOT yet wired to the microphone or the interface; no test with a human voice.

### 10.12 Security merge from Athena

Status: PLAN, no code changed. Goal: API keys stay in the vault and nothing sends them out.
Athena paths are under `~/Projects/athena/src/`. Line numbers were read on 2026-12-31 and may move while other work is in progress.
Ranked by how directly a key or file secret can leave the machine. "Read" means found by reading the code, not reproduced.

| # | Control | Athena source | Bribey today | Target file and change | Test to add (expected result) | Risk |
|---|---|---|---|---|---|---|
| 1 | Secret scan of everything sent to a model, and of tool results | `scanner.rs:484,515`; `agent.rs:120,168` | MISSING. Files are skipped by name only (`bribey-harness/src/workspace.rs:15`), so a key inside a source file is sent | New `bribey-core/src/scanner.rs` (`bribey-harness` does not depend on `bribey-providers`); call it in `ProviderModel::complete` (`lib.rs:666`) so HTTP, CLI and GGUF routes share one gate; redact tool results in `bribey-harness/src/tools.rs` | `key_in_message_blocks_the_call` (error, zero requests, fake CLI not started); `key_in_tool_result_is_redacted_before_next_request` | High. False positives block real work; error must name the kind, never the value |
| 2 | URL policy and host pin before a key is attached | `provider.rs:190,198`; `provider/ssrf.rs` | MISSING. A user `providers.toml` (or `BRIBEY_PROVIDERS`) can send a key to any URL, including plain HTTP (read) | `bribey-providers/src/lib.rs`: check before headers are sent, in `list_models` (296) and `http_post_once` (614). HTTPS unless loopback (keeps `tests/wire.rs` fixtures valid; deliberately looser than Athena, which allows loopback only for local providers). NEW work, not in Athena beyond Anthropic: a built-in `key_env` goes only to its built-in host; Azure, Bedrock, Vertex placeholders stay user-set | `key_not_sent_over_http_or_to_foreign_host`: error before connect; loopback still works | High. Breaks users who proxy a vendor; they must use their own `key_env` |
| 3 | Server error text cannot echo the key | `provider/transport.rs:151` (status only, never the body) | PARTIAL, likely hole (read). `redact` (`lib.rs:167`) replaces the whole `Bearer <key>` value, so a body with the bare key passes | `lib.rs:167`: also redact the value with `Bearer ` removed; run row 1's scanner on the detail | `error_body_with_bare_key_is_redacted`: 401 echoing the key shows `[redacted]` | Low |
| 4 | Child environment is an allowlist | `tools/shell.rs:24-75` | PARTIAL. Checks use `env_clear` (`verify.rs:214`). `scrub_env` (`lib.rs:179`) is a denylist of catalog key names; other secrets pass. `token_from_cmd` (`lib.rs:188`) and the login spawn (`bribey-cli/src/main.rs:93`) skip it | `lib.rs:179` allowlist; call it at both missed spawns | `child_env_has_only_allowed_names`: a planted `CUSTOM_CORP_SECRET` is absent | Medium. Vendor CLIs, gcloud and browser login may need proxy, cert, XDG or DISPLAY variables; add by name after a live check |
| 5 | Vendor CLI never starts in the workspace; user settings only | `auth/subscription.rs:81-90,291-302` | MISSING. `run_bounded` (`lib.rs:527`), `run_bounded_argv` (`lib.rs:343`) and the login spawn (`main.rs:93`) set no directory, so a cloned repo's CLI config can set hooks or endpoints | All three spawns: resolve a bare name such as `claude` on PATH, then `current_dir` to its folder (keep the codex `-o` path absolute); add `--setting-sources user --no-session-persistence` for claude | `cli_never_starts_in_callers_directory` (fake CLI prints cwd) | Medium. Generic CLIs may expect the project directory |
| 6 | SSRF and DNS-rebinding guard | `provider/ssrf.rs:57-160`; `provider/transport.rs:107` | MISSING. Redirect refusal only (`lib.rs:162`) | `no_redirects()`: add a checking resolver; loopback only for local routes | `private_and_metadata_addresses_refused` (169.254.169.254, 10/8, mixed DNS answer) | Medium. LAN model servers need an explicit opt-in |
| 7 | Writes cannot leave the project or plant code that runs later | `tools.rs:119,148,178-200` | PARTIAL (read). `changes::apply` (`changes.rs:63`) writes through a source symlink that staging skipped, as parent or final component; rollback of an `Add` calls `remove_file`, so it can overwrite or delete an outside file. The only write tool edits existing files, so an `Add` needs a check run to create the file (effect of `--allow` scope not checked). `.cargo`, `.envrc`, `.vscode`, `.githooks`, `.husky` are writable | `bribey-harness/src/changes.rs`: before any write, refuse symlinked components (leaf included) and code-running names; same name refusal in the edit tool (`tools.rs:132`) for an early error. Not in `safe_rel`, which also guards reads | `apply_refuses_symlinked_parent`, `apply_refuses_symlink_leaf`, `rollback_never_removes_outside_file`, `apply_refuses_code_config` | Medium. Narrow route, outside damage if hit |
| 8 | Owner-only files and folders (0600/0700) | `vault.rs:542-585`; `sessions.rs:165` | Vault HAVE. MISSING for sessions (`tui.rs:476`), `keys.txt` (`keys.rs:62`), `accounts.toml` (`main.rs:202`), ledger (`ledger.rs:29` and `diagnostics.rs:65`), patch (`run.rs:176`) | Export the private-write helpers from `bribey-vault`; use at those six places (`bribey-harness` gains a `bribey-vault` dependency); also tighten files that already exist | `private_files_are_owner_only`, including a pre-existing 0644 file | Low |
| 9 | Vault read-modify-write under one lock | `credentials.rs:302-355` | PARTIAL. Only `Store::save` locks; two `key set` runs can lose a key | `bribey-vault/src/store.rs`: one `update` method holding the lock; use in `keys_cmd.rs` | `concurrent_sets_keep_every_key` | Low. Do not take the lock twice |
| 10 | Keys held as wiped secrets | `config/secret.rs:9` | PARTIAL. `keys.rs` keeps plain `String`s | `bribey-providers/src/keys.rs`: keep `SecretString` until the header is built | Type check: `lookup` returns `SecretString` | Low. Header copies inside `ureq` remain |
| 11 | Response size cap, HTML refusal | `provider.rs:32`; `provider/transport.rs:212,415` | PARTIAL. `into_string` is capped at 10 MB but the success path `into_json` has no cap (ureq 2.12.1); CLI output is unbounded | `lib.rs` `drain` and HTTP read | `oversize_and_html_replies_refused` | Low |
| 12 | Terminal control characters escaped in shown text | `tools/approval.rs:10-20` | MISSING (no `is_control` filter found outside key input) | `bribey-cli` output paths and approval question | `escape_sequences_are_shown_not_run` | Low |
| 13 | `scan --staged` and `cargo deny` | `scanner.rs:556`; `athena/deny.toml` | MISSING | `bribey-cli` command using row 1; copy `deny.toml` | `staged_key_fails_scan`; `cargo deny check` passes | Low |

Already covered, no work: encrypted vault, symlink refusal and atomic write (`bribey-vault`); redirect refusal (`lib.rs:162`); tool path rules (`workspace.rs` `safe_rel`); check environment allowlist (`verify.rs:187`); no core dump or memory read on Linux (`main.rs:448`, other Unix not covered). Cross-provider fallback rules (T-R1 to T-R3) are N/A: a grep of `ceo-*/src` for "fallback" finds no provider fallback.

Other Athena threat-model items:
- T-S2 shell approval: N/A, Bribey has no shell tool.
- T-P1 approval for each write: not ported; Bribey's approver is for deletion only. Product decision.
- T-R4 resume keeps workspace rules: N/A, Bribey has no per-workspace routing rules.
- Credential broker leases and audit: not ported; does not stop a key leaving.
- T-C1 login token: Bribey also delegates to vendor CLIs (rows 4 and 5); `token_cmd` routes do read a token. OAuth engine: not ported.
- T-C2: row 13. T-L1, T-L2 and action pins: N/A, Bribey has no `.github`.

Not from Athena but affects the goal (your decision): checks run fixed argv, but that runs code the model may have edited. When `sandbox_mode()` (`verify.rs:148`) is `bwrap` it has network access, and `.cargo`, `.local`, `.nvm`, `.rustup` stay readable; when `none` it can read the whole home folder, including the vault file and sessions. Athena does not sandbox either (its T-S3). Until this is settled, "nothing goes out" is not guaranteed.

Build order: rows 1-3 (direct key leaks), then 7, 4, 5, then 6 and 8, then the rest. Keep the Apache-2.0 notice on copied code.
- Cleanup inventory (ECC refactor-cleaner, /tmp/claude-1000/cleanup-inventory.md): nearly all of Bribey is untracked in git, so deletions cannot be undone; commit or archive first. `.gitignore` skips `runs/`, which holds the bench ledger, so a normal commit misses it. Stale per-crate Cargo.lock files, old target folders and __pycache__ directories are candidates, but deleting needs the user's approval. The README describes the removed Python harness and needs a rewrite.
- Storage (measured): source code is about 0.5 MB; the release binary is about 7 MB. Build output is the cost: workspace target/ 4.9 GB (debug 4.2 GB, release 0.8 GB); stray per-crate target/ folders in bribey-cli, bribey-providers and bribey-core about 0.7 GB; Athena target/ 2.0 GB; Bribey-archive/build-cache 2.5 GB. Downloaded models (Hugging Face cache 61 GB, unsloth 25 GB) are the user's files and are not part of the harness. Done: dev builds without debug info and a stripped release binary (Cargo.toml). Proposed, needs approval: delete the stray per-crate target folders and the debug build folder (regenerable with cargo build).
- Model check (verified live, one short question each): through Bribey's claude-sub route with model "sonnet", the reply came back and reported claude-sonnet-5-6 as the model that ran. Default route (no model set): the CLI chose claude-haiku-5-5 while the label said "claude-cli-default", so the route now shows the model that answered. Each call also sent about 80,000 input tokens (the CLI's own context), which matters for quota. Codex and Antigravity do not report the model that answered; that is still unverified.
- Review list from the user (8 items) assigned to agents: preserve successful runs (run.rs), file creation and code search (tools.rs), real cancellation (providers), verification boundaries (verify.rs), README and help (main.rs/README). Interface items (terminal connected to coding, progress and context, resumable tasks) follow after those land.
