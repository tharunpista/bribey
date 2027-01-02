# Direct tool checks by owning layer

These checks invoke tool implementations or scripted harness calls without a live model. `Fake` model replies in CLI tests supply deterministic tool-call requests; the tools themselves execute normally. The GPU matrix is a separate model-routing check and must not be used as evidence that the owning tool is correct.

The single-command direct probe is `cargo test -p bribey-harness --test tool_owner_matrix`. It calls `find_symbol`, `find_references`, `grep`, `glob`, `web_search`, `web_read` and `deep_research` through `ChatTools::run`, then asserts the result evidence and negative controls. Its duplicate `alpha` definitions check that `find_symbol` returns both path/line hits and that the `path` argument isolates the requested file. `tool_search` and `task` belong to CLI orchestration, so their direct checks use the scripted `Fake` replies in the CLI test suite.

The direct probe caught search argument bugs: malformed `ignore_case`, `path`, and `focus` values were silently treated as defaults, and `grep` silently clamped `context` above its documented limit. The owning handlers now reject those values. The probe checks case-insensitive literal matches, result scope, malformed values, and out-of-range context.

| Tool | Owning layer | Direct check | What it exercises |
|---|---|---|---|
| `find_references` | harness navigation and CLI dispatch | `cargo test -p bribey-harness nav::tests::caller_filter_runs_before_limits_and_keeps_mixed_lines`; `cargo test -p bribey-cli --bin bribey agent::tests::relationship_and_research_routes` | Call filtering, relationship labels, typed argument handling and tool result returned to the caller |
| `find_symbol` | harness navigation and CLI dispatch | `cargo test -p bribey-harness nav::tests::definitions_and_uses_in_three_languages_skip_comments_and_strings`; `cargo test -p bribey-cli --bin bribey agent::tests::direct_search_and_delegation_round_trip` | Definitions across supported languages and actual dispatch |
| `grep` | harness file search | `cargo test -p bribey-harness tools::tests::grep_glob_list_and_read_find_things_and_skip_what_rules_hide`; `cargo test -p bribey-cli --bin bribey agent::tests::grep_finds_a_line` | Search result content and project permission filtering |
| `glob` | harness file search | `cargo test -p bribey-harness tools::tests::grep_glob_list_and_read_find_things_and_skip_what_rules_hide`; `cargo test -p bribey-cli --bin bribey agent::tests::direct_search_and_delegation_round_trip` | Matched paths, relative scope and the real dispatch path |
| `tool_search` | CLI discovery | `cargo test -p bribey-cli --bin bribey tool_search_routes_delegation_to_task_and_filters_mode`; `cargo test -p bribey-cli --bin bribey agent::tests::direct_search_and_delegation_round_trip` | Ranking, schema activation and filtering against offered tools |
| `web_search` | harness search | `cargo test -p bribey-harness --test offline_research` | Offline archive ranking, returned URLs/snippets, permission refusal and no-network behavior |
| `web_read` | harness reader | `cargo test -p bribey-harness web_read::tests::` and `cargo test -p bribey-harness --test offline_research` | Passage selection, URL/date attribution, refusal behavior and archive reads |
| `deep_research` | harness reader plus CLI research review | `cargo test -p bribey-harness web_read::tests::deep_checks_have_independent_gates_and_reject_malformed_inputs`; `cargo test -p bribey-harness --test offline_research`; `cargo test -p bribey-cli --bin bribey agent::tests::relationship_and_research_routes` | Two independent checks, offline evidence flow, refusal and incomplete-evidence review |
| `task` | CLI orchestration and harness subagents | `cargo test -p bribey-cli --bin bribey agent::tests::direct_search_and_delegation_round_trip`; `cargo test -p bribey-harness --test subagents` | Parent-to-child dispatch, actual child tools, bounded result return and permission enforcement |

Run from the repository root. In this workspace the native llama dependencies need the build's runtime libraries on the loader path, for example:

```sh
export LD_LIBRARY_PATH=/tmp/bribey-llama-libs
```

The local harness sandbox denies loopback sockets, so the `web_search` endpoint tests that use a local TCP server cannot run here. The offline archive test does run and verifies the owning handler without network access. The `web_read` test named `a_real_page_gives_relevant_passages` is intentionally ignored because it needs the network.
