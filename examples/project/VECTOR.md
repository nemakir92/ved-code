# Project instructions (example)
- Build: `cargo build`; test: `cargo test`; lint: `cargo clippy --all-targets -- -D warnings`.
- Error handling: `anyhow` in binaries, `thiserror` in libraries. No `unwrap()` outside tests.
- Every bug fix gets a regression test.
- Never edit files under `migrations/` — create a new migration instead.
