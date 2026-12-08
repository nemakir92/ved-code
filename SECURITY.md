# Security policy

Venus Code runs a language model that can read your code and run commands, so security problems
in it matter. Thank you for reporting them responsibly.

## Reporting a vulnerability

**Please don't open a public issue.** Report privately through GitHub:
**Security → Report a vulnerability** on this repository (private vulnerability reporting).

Include what you can:
- the version (`venus --version`) and OS;
- what an attacker controls (a repository, a web page, an MCP server, a model reply…);
- steps or a proof of concept, and what happens versus what should.

What to expect:
- an acknowledgement within **3 working days**;
- an assessment and a plan within **10 working days**;
- a fix released as a patch version, with credit to you in the release notes unless you'd
  rather stay anonymous. We ask that you wait for the fix (or 90 days) before publishing.

## In scope

Anything that lets content the user didn't approve cause effects they didn't approve, for example:
- escaping the OS sandbox or the permission system (hard guards, protected paths, deny rules);
- reading stored API keys or other credentials from inside an agent session;
- prompt injection that leads to actions **without** the approvals the current mode requires;
- `venus serve` accepting connections it shouldn't (token or origin checks);
- the cloud proxy leaking keys or forwarding beyond the model endpoint;
- tampering with releases, the installer or `venus update` verification;
- managed-settings policies that can be bypassed by a user or repository.

Out of scope: things the user explicitly allowed (bypass mode, `--dangerously-skip-sandbox`,
allow-rules they wrote), model output quality, and attacks needing an already-compromised machine.

## Supported versions

Only the latest release gets security fixes. `venus update` installs it.

## How we verify releases

Every release archive comes with a SHA-256 checksum, a GitHub build-provenance attestation and a
CycloneDX SBOM. See [docs/SECURITY.md](docs/SECURITY.md#verifying-a-release) for how to check them
and for the full threat model.
