---
name: user-commits
description: the user commits and pushes; never stage or commit unprompted
metadata:
  type: feedback
---

Do not run `git add`, `git commit` or `git push` unless the user asks. Once `git add .` was run after the user typed it into the wrong place; it was undone with `git restore --staged .`.

**Why:** the user decides what goes in each commit.

**How to apply:** suggest a message ([[suggest-commit-message]]); if a commit is asked for, end the message with `Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>`. Keep the user's email and personal details out of anything sent to outside services.
