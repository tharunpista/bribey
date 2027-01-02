# Bribey gaps and Harness² adoption

Reference: Google Research Harness², local checkout 6868817, Apache 2.0. The architecture is described in the upstream README. The probe runner accepts a baseline or candidate binary and can save/reload JSONL results. Use the same model, backend, deadline and selected tools for each probe. Automated candidate selection remains open. No upstream source has been copied.

| Priority | Gap in Bribey | Owning layer | Reuse or build |
|---|---|---|---|
| 1 | Repeatable per-model, per-tool results with independent assertions | CLI, provider, harness | Adapt Harness² benchmark adapter and probe reporting. Bribey supplies the tasks, tool events and expected results. |
| 1 | Failures can be hidden by exit 0 in piped chat. Long inference can appear stalled. | CLI and provider runtime | Build explicit turn status, bounded deadlines and model load progress. Keep runner kills distinct from engine exits. |
| 1 | Native, tagged and JSON calls have different failure modes. | Core protocol and providers | Build a shared validation and recovery path against real model fixtures. |
| 1 | Tool routing needs measured improvement against a baseline. | CLI discovery | Adapt Harness² propose, probe and compose using one fixed model and identical fixtures. |
| 1 | Web citations validate URLs but can accompany incorrect claims. | Research CLI and web reader | Build passage provenance and claim checks with known-answer evidence. |
| 2 | Lexical symbol search does not resolve aliases, dispatch or scope. | Harness navigation | Build or integrate a symbol index. Harness² does not supply one. |
| 2 | Chat and staged runs have separate orchestration and different recovery. | CLI, core runtime, staged kernel | Share call and result handling and preserve the permission boundaries. |
| 2 | Recovery omits full execution state and safe resumption of interrupted actions. | Staged runtime and checkpoints | Build durable state and explicit replay rules for side effects. |
| 2 | Learning exists, but changes lack comparative rollout gates and regression checks. | Company learning and evaluation | Adapt Harness² isolated candidate trees, budget accounting and trace-backed selection. |
| 2 | Delegation can return unsupported findings. | Harness subagents | Build evidence returns and parent review before accepting conclusions. |
| 3 | Live search depends on endpoint setup. GPU and subscription routes have environment-specific prerequisites. | Search and provider engines | Build readiness and diagnostics around existing routes. Validate on the host where devices and network are available. |

Useful upstream files include core/context.py and core/tree.py for isolated candidates, core/ledger.py for accounting, and core/selection.py for evidence-based selection. Port the smallest useful parts after establishing a stable baseline. Keep permissions and dispatch in Bribey. Avoid copying benchmark adapters and third-party assets without reviewing their separate licensing and dependencies.

## Current probe evidence

The nine-tool CPU batch in this restricted session hit a 65-second deadline on Claude, Muse Glimmer, Inkling and Ministral before recording any tool result. The runner sent SIGKILL in those cases. Codex reported read-only state before inference and piped chat exited 0. The Qwen4 batch exposed two fixture bugs, shard names lost by resolving symlinks and a project placed inside the protected settings directory. Both fixture issues were corrected in the runner. Existing host evidence confirms GPU deep_research dispatch, with an incorrect subprocess cleanup claim in synthesis.

Gemini, Kimi, Grok and Qwen subscription routes reported unverified setup. Antigravity reported no sign-in. Ollama, LM Studio and the generic local HTTP route had no reachable server. None of those routes produced a tool verdict.

After those fixture fixes, the single-tool Qwen4 CPU probe loaded successfully and emitted a tagged call with a bare tool name on its own line. The core parser returned it as answer text and the harness received no call. The parser now accepts this shape for known schemas, with a regression test. A live retry is needed to measure model behavior after this change.


## First paired probe

The same Qwen4 CPU fixture was run against the saved binary and the rebuilt binary. Both rejected calls_only when Qwen4 supplied a quoted Boolean. The next parser revision normalizes quoted Boolean values in tagged calls for schema fields declared Boolean. The core regression covers the observed spelling. The probe now records a fixture verdict separately from the tool dispatch result and records elapsed time and process outcome. Its evidence checks match expected strings, so they can miss unsupported extra claims.

The Codex startup failure now exits 2 in piped chat. The previous run exited 0 while reporting the same read-only state error. This corrects the CLI status and does not resolve the environment failure.

The live Qwen4 CPU retry after Boolean normalization recorded one successful find_references call, no errors and the expected src/a.rs:2 evidence. It passed in 31.98 seconds. One successful fixture does not establish reliability across models or tools.


## Per-tool comparison

Build the debug CLI and preserve the baseline executable before rebuilding the candidate. Run the matrix with both binaries and the same model file:

```sh
python3 scripts/model_tool_matrix.py --baseline /path/to/baseline --binary target/debug/bribey --save-results /tmp/bribey-candidate.jsonl --report /tmp/bribey-candidate-summary.json /path/to/model.gguf
```

Select several tools by repeating `--tool`. Omit the option to run all nine fixtures. `--runs N` repeats each fixture in fresh projects and processes. GGUF probes request GPU offload by default; add `--cpu` for a CPU comparison. Each fixture has positive and negative assertions over the actual tool result, checked before the model can paraphrase it. Normal tool logs retain their existing output privacy. The runner emits one JSON row per run, a summary, and exits nonzero for candidate failures or incomparable results. A baseline that executes the tool but lacks the evaluation hook is incomparable.

To save a baseline and compare later candidates against it:

```sh
python3 scripts/model_tool_matrix.py --save-results /tmp/bribey-baseline.jsonl --report /tmp/bribey-baseline-summary.json claude-sub
python3 scripts/model_tool_matrix.py --baseline-results /tmp/bribey-baseline.jsonl --save-results /tmp/bribey-candidate.jsonl --report /tmp/bribey-comparison.json claude-sub
```

Comparisons use model, tool, run number and a hash of the fixture contract. Missing rows or changed assertions are marked incomparable. Run the baseline and candidate with the same provider identity and settings. Saved output tails can contain model-generated text from the synthetic fixture; keep evaluation artifacts private.

These are deterministic content predicates over the tool output. They do not verify general answer quality, and the web probes use archived fixtures. Repeated runs report individual outcomes, but attribution of a stochastic model variation still requires a larger evaluation sample.
