# Live tool assessment

Date: 2027-01-02

Updated after additional owning-layer fixes.

## Method

Ran Bribey with qwen4-local against disposable Rust projects. The original profile requested automatic GPU fitting, but the host device is not exposed to this session, so runs used CPU. Tested the real model call, harness dispatch, tool result and final response. No credentials or user project data were used.

## First-principles results

A tool passes only if the model can discover it, provide usable arguments, the harness enforces its rules, and the returned evidence supports the answer.

| Tool / capability | Observed result | Status | Owning layer |
|---|---|---|---|
| list | Returned the disposable project folders | Pass | Harness: bribey-harness/src/tools.rs |
| find_symbol | Returned src/a.rs:1 for target | Pass | Harness scanner: bribey-harness/src/nav.rs; dispatch in tools.rs |
| find_references | Returned definition and caller lines; malformed boolean words were rejected on the first run | Fixed and rechecked | Core text-call parser: bribey-core/src/protocol.rs; schema and search in harness |
| grep | Literal target( search returned matching source lines | Pass | Harness: bribey-harness/src/tools.rs |
| glob | Project-only **/*.rs search returned both Rust files; model also made malformed calls before succeeding | Partial | Harness search in tools.rs; model-call handling in core protocol |
| tool_search | Model called it, then correctly identified task/web tools as unavailable in ask. That command only offers read tools. A query for delegation was not followed by the model in the earlier run. | Query ranking test added; live follow-through remains model-dependent | CLI: bribey-cli/src/discovery.rs and agent.rs |
| task | Full chat call launched a read-only subagent. Child called find_references, read, and glob, then found src/a.rs:2. | Pass | Harness delegation in bribey-harness/src/tools.rs and subagents.rs; orchestration in CLI agent.rs |
| web_search | Not offered because no search endpoint is configured | Blocked by configuration | Harness: bribey-harness/src/search.rs; profile config |
| web_read | Not exercised with a live model. Explicit-page fetch depends on external network, unavailable in this run | Blocked by environment | Harness: bribey-harness/src/web_read.rs and fetch policy |
| deep_research | Not exercised end-to-end. Requires web pages or configured search | Blocked by web prerequisites | Harness web_read.rs; CLI research.rs |

## Failures found and fixes

| Failure | Evidence | Layer | Resolution |
|---|---|---|---|
| Qwen text output used <tool_call>list> rather than the documented function-tag shape. No list call ran in that turn. | Live chat trace | Core protocol parser | Accept unambiguous shorthand and regression-test it |
| Qwen supplied an invalid boolean value for a find_references field. Strict JSON parsing passed it as a string and the harness rejected it. | Live ask trace | Core protocol parser | Parse yes/y and no/n as booleans for boolean schema fields. The live retry used a plain reference call. Boolean recovery was tested with a simulated tagged call |
| Model asserted tools were unavailable without checking effective availability. | Final answer after an ask run | CLI model instructions and mode-specific discovery | Instructions now require checking the offered tool set and only reporting successful calls. Full chat delegated successfully. Model compliance still needs more live runs |
| Nvidia GPU not accessible | No /dev/nvidia*; llama.cpp --list-devices returned none; Qwen served on CPU | Host/container device exposure | Not fixable in workspace code. Host must expose driver device handles |
| Codex signed in but unable to initialize writable state | CLI returned codex is installed but not signed in after writable state redirected to /tmp | Provider environment/auth | Not tested against a Codex model |
| API provider readiness trusted the vault name index even when the noninteractive process had not unlocked the vault | NVIDIA appeared ready, then request failed before network/model call | Provider credentials/readiness | Fixed and live-checked: provider readiness now checks that the process can retrieve a key and reports the locked-vault state explicitly |

## Follow-up work in owning layers

- Core protocol now documents strict JSON booleans and integers in text mode. It accepts the observed Qwen shorthand and yes/no booleans.
- CLI tool search now ranks near-best matches and has coverage for read-only delegation discovery. The model still needs live evaluation for correctly acting on returned results.
- Harness web search, reading and deep research have fixture coverage. Live use still requires an endpoint and permitted network. Those are environment prerequisites, not green test results.
- Provider readiness now checks usable credentials, not just the vault name index. API execution still needs the real vault passphrase or an exported key.
- GPU device exposure and Codex sign-in remain host setup issues. Source changes cannot create driver device handles or sign in Codex.

## Current blunt assessment

The local file search and read loop works for a simple Rust project. Delegation works on the local model. This is not a full nine-tool pass: web tools lack prerequisites, Codex startup is blocked, and the live model can still emit malformed arguments and make unsupported claims. Symbol search is lexical and can confuse same-named symbols across scopes. These checks establish behavior for this fixture, not broad production reliability.


## Latest unblock checks

- Search and web reader: a synthetic two-page archive passed search, permission refusal and two-question retrieval through the real handlers. Live HTTPS remains unverified. See the CPU synthesis run below.
- Local runtime: the built-in Qwen4 route now requires GPU offload. Both model listing and invocation refused to proceed here. Previous successful CPU results predate this change.
- Codex provider: login status succeeded with a read-only warning. Even ephemeral execution failed during app-server initialization. A separate empty profile had no login and does not represent the original account.
- Test infrastructure: the earlier full provider run had two socket permission failures. The repository-wide formatting check also remains unresolved.

## Qwen4 synthesis on installed Python 3.12 docstrings

The first CPU run retrieved pages but omitted both answers. The reader discarded evidence beyond 600 bytes on a single line. After overlapping passage windows were added, a second run produced Markdown instead of an executable call. After updating the no-evidence prompt, the third run recorded a successful deep_research result (3,118 bytes) and returned both expected facts with both source URLs in 47.35 seconds. The successful run called the tool directly, so recovery after a malformed call remains unproven live. The model also extrapolated indefinite blocking from the socket default, beyond the supplied passage. URL matching alone cannot establish factual support.

The GPU profile failed before inference, TCP socket creation was denied, and Codex login reported read-only state. No live HTTPS, GPU or Luna result was obtained.


## Host GPU run

The host terminal reported Qwen4 inference on the RTX 5060 Ti in 6.26 seconds, with all layers offloaded and some weights in system memory. The answer incorrectly said subprocess.run leaves cleanup to the caller. The installed Python implementation kills the child, waits for cleanup, and re-raises TimeoutExpired. The old smoke check accepted the response because it matched keywords and URLs. The fixture now includes the implementation branch and checks for the cleanup statement. This remains a phrase check.


## Per-model tool probe runner, revision 2

The matrix runner now gives every one of the nine tools a fixture contract with positive and negative output predicates. A contract hash is stored on every row. Runs can be repeated in fresh processes, saved as JSONL, compared against a previous result file, or compared by running a baseline executable. Missing rows, changed contracts and old binaries without the probe hook are marked incomparable. It emits per-run outcomes and an aggregate report.

Runner plumbing was checked with a deterministic fake CLI: saving a passing baseline, comparing an identical passing result (`unchanged`), and comparing a wrong result (`regression`, nonzero exit) all behaved as intended. The fake CLI does not count as model or tool correctness evidence.

The live `claude-sub` matrix was started. `find_references` and `find_symbol` each reached the 90-second deadline with no model response and no tool call, matching the earlier Claude CLI hang. The sweep was stopped after the second identical provider failure. Current process readiness says the Claude CLI is signed in, but that does not establish that it can complete a model turn here. Qwen4 cannot run in this session because no GPU device is exposed; API routes lack usable keys; local HTTP model servers are not running.

Harness-specific verification: navigation tests (7), tool-dispatch tests (56), and the offline archive research integration test (1) passed when using the available local llama shared-library aliases. The full harness suite reached 256 passes, 10 failures and 1 ignored test; all failures involved sandbox-denied sockets or browser startup. The CLI suite reached 127 passes and 2 failures, both local socket permission errors. Workspace-wide `cargo fmt --check` still reports pre-existing formatting differences across many files; no repository-wide reformat was applied.

These probes still validate deterministic fixture output predicates, not broad semantic answer correctness. Web probes use synthetic archived pages, and there is no live model pass yet for all nine tools. The runner and fixtures are ready for that pass once a model route completes tool calls in this environment.
