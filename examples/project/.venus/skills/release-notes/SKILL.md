---
name: release-notes
description: Write user-facing release notes from git history between two tags
---
# Release notes
1. Determine the range: `git describe --tags --abbrev=0` for the last tag unless the user gave one; range = `<tag>..HEAD`.
2. Collect commits: `git log --no-merges --pretty='%h %s' <range>` and merged PR titles if `gh` is available.
3. Group into: ✨ Features, 🐛 Fixes, ⚡ Performance, 🔒 Security, 💥 Breaking changes, 🧹 Internal (omit empty groups; drop pure chores).
4. Rewrite each item for users (what changed and why it matters), not commit-speak. Link PR numbers.
5. Write to `RELEASE_NOTES.md` (prepend a new section with the version and date); show the result.
