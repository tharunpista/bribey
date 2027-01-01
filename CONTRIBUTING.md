# Contributing to Bribey

Thanks for looking at Bribey. This guide covers how to build, test and submit a change.

> **Status:** the README says the project is not accepting pull requests yet. Until the maintainer changes that, open an issue first and wait for a reply before writing code.

## Build and test

You need a stable Rust toolchain (edition 2024), installed with [rustup](https://rustup.rs).

```sh
cargo build --workspace
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets -- -D warnings
```

Clippy runs with `-D warnings`: a warning fails the gate, the same as in CI.

Tests must pass on Linux, macOS and Windows. CI runs the clippy and test commands on all three. Tests that compare file bytes depend on Git not rewriting line endings, so keep `core.autocrlf` off when you clone on Windows.

## Commit messages

Match the existing history: a short area name, a colon, then an imperative summary, with the subject about 70 characters or less.

```
bribey-harness: refuse checks on unsupported platforms
README: add installer commands for Linux and macOS
```

Use a body when the reason for the change is not obvious from the diff. Keep one logical change per commit.

## Pull requests

- Open an issue first for anything larger than a small fix.
- Every pull request needs tests that fail before the change and pass after it. A behaviour change with no test will be asked to add one.
- Fill in the pull request template, including the checkboxes for each OS.
- `cargo test --workspace` and the clippy command above must pass locally before you push.
- Keep the diff focused. Unrelated cleanups belong in a separate pull request.

## Security

Do not report vulnerabilities in a public issue. See [SECURITY.md](SECURITY.md).

## Conduct

Participation is governed by the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

The root `LICENSE` file (PolyForm Noncommercial 1.0.0) applies to contributions. See the README License section for the open conflict with `bribey-vault`.
