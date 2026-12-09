# Venus Code — instructions for agents working on this repo
- Project status, owner workflow, release steps and roadmap: `HANDOFF.md`. Read it first.
- Build: `cargo build`. Unit tests: `cargo test`. E2E + SDK tests: `cargo build && python3 -m unittest discover python/tests`.
- Lint: `cargo clippy --all-targets` and `cargo fmt --all`.
- Security code lives in `crates/venus-core/src/security/`. Any change there needs a unit test proving the guard still holds,
  and an e2e test in `python/tests/test_e2e.py` if behaviour is user-visible.
- The core never prints; all output goes through `AgentEvent`. Surfaces (CLI, SDKs) render events.
- Keep provider adapters free of harness logic: they only translate `types.rs` to and from the wire format.
