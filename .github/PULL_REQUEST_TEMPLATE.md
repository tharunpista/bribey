## Summary

<!-- What changes, and why. Link the issue if there is one: Closes #. -->

## Tests

- [ ] `cargo test --workspace --no-fail-fast` passes locally
- [ ] New or changed behaviour has a test that fails without this change
- [ ] Tested on Linux
- [ ] Tested on macOS (or CI run checked)
- [ ] Tested on Windows (or CI run checked)

## Lint

- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes

## Checklist

- [ ] Commit messages follow the repository format (`area: summary`)
- [ ] Docs updated if behaviour or commands changed (README, CHANGELOG under Unreleased)
- [ ] No secrets, keys, vault files or local paths in the diff
- [ ] Permission and sandbox behaviour is unchanged, or the change is described below
