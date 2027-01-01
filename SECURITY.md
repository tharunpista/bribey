# Security Policy

## Supported versions

Bribey is pre-release. Only the latest commit on `main` receives security fixes.

| Version | Supported |
|---|---|
| `main` | Yes |
| 0.1.0 and earlier tags | No |

## Reporting a vulnerability

Do not open a public issue for a security problem. Report it privately through GitHub security advisories:

1. Go to the repository's **Security** tab.
2. Choose **Report a vulnerability**.
3. Describe the problem, the steps to reproduce it, and the version or commit you tested.

You should get an acknowledgement within a few days. Fixes are developed in a private advisory and published together with a note in the changelog.

## Security model

Bribey asks for approval before it edits files, runs shell commands or fetches URLs, and it records each decision in an audit log. Protected paths such as `.git`, `.bribey` and secret-looking files are always denied. Shell commands and checks run in a Landlock and seccomp sandbox on Linux only. On macOS and Windows no sandbox exists yet, so those commands are refused unless you explicitly allow unsandboxed checks. API keys are stored in an encrypted vault. The full list of guarantees and limits is in the **Sandbox** and **Keys and privacy** sections of the [README](README.md#sandbox).
