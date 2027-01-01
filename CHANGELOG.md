# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project will use [Semantic Versioning](https://semver.org/spec/v2.0.0.html) once it has a release.

## [Unreleased]

### Added
- Lifecycle hooks: `[[hook]]` (`event` = pre_tool | post_tool | stop | session_start, `match`, `argv`, `timeout_secs`) in
  `SETTINGS/settings.toml` and `DIR/.bribey/settings.toml`. JSON on stdin, exit 0 allows, exit 2 blocks; project hooks
  need `bribey hooks trust` (saved in `SETTINGS/hook_trust.toml`, never in the project); calls are logged to `runs/<id>/hooks.jsonl`. Task runs only, not
  the chat.

- Windows opt-in for the shell tools, off by default: `windows_shell = "job-object"` in the user `settings.toml`. No file or network confinement.
- Rust workspace of five crates: `ceo-core` (agent loop and limits), `ceo-harness` (tools, permissions, coding runs, checks, sandbox, memory, cost), `ceo-providers` (model routes, catalog, local GGUF runtime), `ceo-vault` (encrypted key storage) and `ceo-cli` (the `bribey` binary).
- Interactive terminal session, `bribey run` for staged coding runs, and `bribey setup`, `doctor` and `key` commands.
- Permission modes (`ask`, `accept-edits`, `plan`, `dont-ask`), a permissions rules file, and an audit log of every decision.
- Linux sandbox using Landlock and seccomp; `bribey doctor` reports its state.
- Encrypted key vault (Argon2id and AES-256-GCM).
- Skill files in `skills/` (TOML), loaded with `bribey run --skills`.
- Design documents in `docs/design/`.
- GitHub Actions workflow running clippy and tests on Ubuntu, macOS and Windows.
- Community files: contributing guide, security policy, code of conduct, issue and pull request templates.

### Known limits

- Tested on Linux only. macOS and Windows have no installer. Windows has no sandbox; its shell opt-in has not been run on Windows.
- No single-line installer yet.
- Local GGUF models do not yet use the tool format reliably.
- The licence is not settled: the root `LICENSE` is PolyForm Noncommercial 1.0.0, while `ceo-vault` declares Apache-2.0.
