#!/usr/bin/env bash
# Stop hook: don't let the agent finish while the test suite fails (exit 2 => keep working).
if [ -f Cargo.toml ]; then out=$(cargo test -q 2>&1); elif [ -f package.json ]; then out=$(npm test --silent 2>&1); else exit 0; fi
if [ $? -ne 0 ]; then echo "Tests are failing. Fix them before finishing:" >&2; echo "$out" | tail -40 >&2; exit 2; fi
exit 0
