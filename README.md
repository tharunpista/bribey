# Bribey

A terminal front end and coding harness in Rust. `bribey` talks to the models you have signed in to or configured, and `bribey run` executes a coding task against a project with checks and a reviewable patch.

## Build

```sh
cargo build -p bribey-cli     # builds the `bribey` binary
cargo test -p bribey-cli      # runs the CLI tests
bribey --version
```

## Commands

| Command | What it does |
|---|---|
| `bribey` | Opens the interactive session. |
| `bribey chat [--provider NAME]` | Same session, starting on a named route. |
| `bribey ask [--provider NAME] TEXT` | Sends one question and prints the answer. |
| `bribey run --workspace DIR --goal TEXT --check 'CMD ARGS' --allow PATH [...]` | Runs a coding task. Options: `--protect`, `--apply`, `--allow-new-files`, `--allow-delete`, `--max-steps`, `--patch FILE`, `--skills DIR`, `--provider NAME`. Repeat `--check` and `--allow` as needed. |
| `bribey models` | Lists the models and routes found on this machine and their state. |
| `bribey login NAME` | Signs a route in through its vendor CLI. |
| `bribey setup` | Guided model setup. |
| `bribey key set NAME` / `key list` / `key remove NAME` | Manages API keys in the encrypted vault. |
| `bribey doctor` | Checks the environment, including the sandbox state. |
| `bribey stats [--ledger FILE]` | Shows usage from the run ledger (default `runs/ledger.jsonl`). |
| `bribey --version` | Prints the package version. |
| `bribey --help` | Prints the usage summary. |

`--check` splits its value on spaces. There is no shell, so quotes and pipes are not interpreted.

## Interactive session

Slash commands:

- `/models` lists every model and route; pick one by number or name.
- `/connect` adds a model: subscription, API key or local.
- `/resume` reopens a saved conversation.
- `/clear` starts a new conversation.
- `/help` lists the commands.
- `/exit` quits.

## Keys

API keys are entered with `bribey key set NAME` (hidden prompt) and stored encrypted in `~/.config/bribey/credentials.vault`. The vault passphrase comes from `BRIBEY_VAULT_PASSPHRASE` if set, otherwise from a hidden prompt, which needs a terminal. Anything that can read your environment can read that variable, so prefer the prompt.

## Sandbox

`bribey run` executes checks inside bubblewrap when it can create namespaces: the filesystem is read-only, the home folder is hidden, and the network is cut. On machines where bubblewrap cannot create namespaces, checks run **with no sandbox**: on the host filesystem and network, with only an environment allowlist. `bribey doctor` reports which mode applies. Use `--require-sandbox` to refuse to run in that case.

Checks run repository code. Treat untrusted repositories as untrusted code.

## Files

- `runs/ledger.jsonl` is the usage ledger, written in the directory where you run `bribey`.
- Provider settings and the vault live in `~/.config/bribey/`.

## License

See `LICENSE`.
