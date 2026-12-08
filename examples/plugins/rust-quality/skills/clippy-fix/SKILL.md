---
name: clippy-fix
description: Fix all clippy warnings safely
---
Run `cargo clippy --all-targets --message-format short`. Fix warnings in small batches, preferring idiomatic fixes over `#[allow]`.
Re-run clippy and `cargo test` after each batch. Only use `#[allow(...)]` with a comment explaining why.
