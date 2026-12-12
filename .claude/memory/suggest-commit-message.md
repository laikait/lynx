---
name: suggest-commit-message
description: always offer a small commit message when a task finishes and there are uncommitted changes
metadata:
  node_type: memory
  type: feedback
  originSessionId: 603263a2-96d0-4a51-af37-e5a102b5a2f7
  modified: 2026-12-06T21:25:25.732Z
---

When a task is done and its changes are uncommitted, suggest a small commit message with the "what next" list.

**Why:** the user commits and pushes themselves ([[say-what-next]]), so a ready message saves them writing one.

**How to apply:** keep it to one short line, in the style of the repo log (for example "Audit history and the webhook inbox are built"). Do not run git commit unless the user asks.
