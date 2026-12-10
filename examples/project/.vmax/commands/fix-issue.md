---
description: Fix a GitHub issue end-to-end (usage: /fix-issue 123)
---
Fix GitHub issue #$1.
1. Read it with `gh issue view $1 --comments`.
2. Locate the relevant code, reproduce the problem with a failing test first.
3. Implement the minimal fix; run the full test suite and linters until green.
4. Create a branch `fix/issue-$1`, commit with a message referencing #$1, and open a PR with `gh pr create` (summary + test plan).
