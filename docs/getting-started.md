# Getting started

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/nemakir92/vmax/main/install.sh | sh
# or, with Homebrew:
brew install nemakir92/tap/vmax
```

The installer verifies the archive's SHA-256 checksum. Add `VMAX_VERIFY_ATTESTATION=1` to also
verify GitHub's build-provenance attestation (needs `gh`). On Linux, also install `bubblewrap`,
which V-max uses to sandbox shell commands, plus `ripgrep` and `git`. On Windows, use WSL2.

## First run

```bash
cd your-project
vmax
```

On first run V-max asks for a provider, stores your API key in the OS keychain (or a file only you
can read), lets you pick a model, and checks your system. Then type what you want done. Useful
first steps:

- `/init` writes a `VMAX.md` describing how to build and test the project;
- **Shift+Tab** cycles the permission modes: ask before edits → edit automatically → plan (read-only);
- `/effort high` makes the model think harder (or write **ultrathink** in one prompt), and **ctrl+o** shows its reasoning;
- `@path/to/file` attaches a file, and **Ctrl+V** pastes a screenshot;
- `/help` lists every command.

## Other ways to run it

| | |
|---|---|
| Headless / CI | `vmax -p "fix the lint errors" --permission-mode accept-edits --output-format json` |
| VS Code | install the `.vsix` from the release, then open the V-max panel |
| Background jobs | `vmax daemon add ci-watch --every 30m --prompt "…"` |
| Containers | `vmax cloud run "upgrade the logging library" --pr` |
| See usage and spend | `vmax ops` (a local web page) |
| Measure quality | `vmax eval smoke -m anthropic/claude-sonnet-5-5` |

## Updating

`vmax update` downloads the latest release, verifies it and replaces the binary.
Add `--verify-attestation` to also check build provenance.
