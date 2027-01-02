# Working on Bribey

Use the Rust workspace as the source of truth. Older gap lists under docs/design predate several implementations.

## Where to change behavior

| Request | Start here | Boundary |
|---|---|---|
| Change how apps, files and addresses are opened | bribey-harness/src/tool/open.rs | Plain sentences go to the model; `open` asks before launching. |
| Change how windows or websites are operated | bribey-harness/src/tool/desktop.rs, x11.rs, browser.rs | Confirm and password rules are in permission.rs. Keys and clicks go only through `X::guarded`, which checks that the window has the keyboard. |
| Change which tools chat advertises | bribey-harness/src/tools.rs (`ChatTools::offers`) | Every tool the mode allows is sent with every request; there is no deferral. |
| Define a built-in tool | bribey-harness/src/tool/ (one file and a `Def` each), tools.rs for coding runs | Register its schema, context restrictions and handler together. |
| Change model-facing signatures | bribey-core/src/protocol.rs | Derive text from ToolSpec. Native models get schemas directly. |
| Change access decisions | bribey-harness/src/permission.rs | `offers` controls visibility. Execution must still authorize calls. |
| Change tool recovery or structured observations | bribey-core/src/runtime.rs | Both dispatchers authorize each lookup. Preserve limits and cancellation. |
| Change staged edit recovery | bribey-harness/src/checkpoint.rs and bribey-cli/src/run_cmd.rs | Replay only gated text edits on a matching fresh stage. |
| Change search by meaning (documents, notes, kept web pages) | bribey-harness/src/retrieve.rs, tool/find.rs, bribey-providers/src/embed.rs | Code is never indexed. Run the ignored `recall` test before and after a ranking change. |
| Change chat orchestration | bribey-cli/src/agent.rs | Chat operates on the selected project. |
| Change staged execution | bribey-harness/src/run.rs and bribey-core/src/kernel.rs | Work on the candidate copy. Verification decides completion. |
| Change delegated research | bribey-harness/src/subagents.rs | Keep delegated work read-only. |

## Adding a tool

1. Choose which of chat, plan, ask, research and staged tasks need it. Check the defaults in tools.rs, agent.rs and subagents.rs.
2. Define one schema with required fields. Add the handler and permission checks for each supported path.
3. Exercise the real caller with a scripted model. Check native and text calls, invalid inputs, denied actions, and that a direct call cannot bypass the mode.
4. Run the affected checks. Report environmental failures separately from passing tests.

## Focused checks

```sh
cargo test -p bribey-core
cargo test -p bribey-cli --bin bribey agent::tests
cargo test -p bribey-harness --lib tools::tests
cargo test -p bribey-harness --test run_signals --test subagents
cargo build -p bribey-cli
```

Use disposable projects for filesystem tests. Keep the real user's settings and credentials out of fixtures.
