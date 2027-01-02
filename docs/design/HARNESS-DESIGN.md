# Bribey harness: today and target (2027-01-02)

## Today

```
 you ── bribey-cli (tui.rs, main.rs)
          │
          ├─ navigation.rs  (catches some sentences before the model sees them)
          │
          ├─ chat:  agent.rs converse ─┬─ tools ──► ChatTools (tools.rs) ─ permission.rs ─ disk/shell
          │                            └─ NO tools: "/" or too-small context → model can only talk
          │
          └─ task:  coding.rs / run_cmd.rs ─ run.rs ─ kernel.rs ─ checks ─ apply   (a second loop)
                                   │
                          bribey-providers (lib.rs)
             ┌─────────────┬───────┴─────────┬──────────────────────┐
          API keys     claude/codex/agy   local server (HTTP)   GGUF in-process (bribey_llama.c)
          native tools  JSON-in-text       native tools          JSON-in-text, greedy, legacy template
```

Weak points: tools can silently be off; a mode only matters when tools are on; text-protocol routes
run a tool only if the whole reply is JSON; in-process GGUF cannot render newer chat templates
(Inkling) and samples greedily; the UI, not one engine, decides what reaches the model.

## Target

```
 you ── UI (draws, asks yes/no; never decides, never calls a model)
          │  request + mode
          ▼
        ONE turn engine: context → model → tool calls → results → repeat → answer
          │                    └─ Model trait: one request in, reply OR named error out
          │                       (API, CLI, server, in-process GGUF: load once, own template,
          │                        GPU, sampling, stop, timeout, cancel)
          ▼
        Tool registry (ALWAYS on) ─► one permission gate (reads the mode) ─► sandbox ─► disk/shell/apps
          └─ event log (every call, decision, error) → resume, cost, debugging
```

Rules: tools are never removed, only permission changes; every failure shows route, stage and cause;
a coding run is the same engine on a staged copy with checks.

## Modes (one gate, same in chat and runs)

| Mode         | Read | Write/edit | Shell / open app                | Staged run apply     |
|--------------|------|------------|---------------------------------|----------------------|
| ask          | yes  | prompt     | prompt                          | prompt               |
| accept-edits | yes  | yes        | prompt                          | prompt               |
| plan         | yes  | no         | no (no allow rule lifts it)     | no                   |
| dont-ask     | yes  | yes        | yes; removals/downloads confirm | only if checks pass  |

Test-file and protected-path rules stay as they are today.

## Engines and their parts

Five engines. "Where" reuses the existing crates; no new crate unless one engine outgrows its home.

| Engine | Parts | Where | Today |
|---|---|---|---|
| 1 Turn | loop, limits, cancel, context fit, resume | bribey-core (kernel, runtime) | two loops (chat in cli, runs in core) |
| 2 Tool | registry, schemas, permission gate (modes), sandbox, apps, web | bribey-harness | exists; modes and always-on in progress |
| 3 Model | route health, API/CLI/server wires, in-process GGUF (template, GPU, sampling, stop, timeout), per-model settings | bribey-providers | in progress |
| 4 Record | event log, error = route + stage + cause, cost, crash-safe session | bribey-core (new events module) | audit.log and ledger only, partial |
| 5 Screen | tool-call cards, stop, copy, scroll, approval prompt, restore after crash | bribey-cli (tui) | partial |

Model-facing parts kept as editable files (after Harness²'s component split): system prompt,
guardrails, memory, tool guidance, subagents, skills, scripts, plugins.

## Build order (each step ships working, with a real-use check)

1. Tools always on + modes (engine 2). In progress.
2. Local models direct on GPU with per-model settings (engine 3). In progress.
3. Event log: one record per model call, tool call, decision, file read/written, app opened, error
   with stage. JSON lines per session (engine 4). Everything after reads from it.
4. One turn engine: chat and task both drive kernel.rs; a task is the same loop on a staged copy
   plus checks. Delete the chat loop in agent.rs once its tests pass on the new path (engine 1).
5. Screen: render the events (engine 5): tool calls live, Esc stops the running tool, copy last
   output, restore the terminal on panic or signal, reopen the session after a crash.

Done means: works in the real binary in all four modes, on Claude and on one local GPU model.
