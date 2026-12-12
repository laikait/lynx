---
name: no-live-lphp-sites
description: "No live LPHP sites exist, so LYNX need not take over any existing users or password hashes"
metadata:
  node_type: memory
  type: project
  originSessionId: 603263a2-96d0-4a51-af37-e5a102b5a2f7
  modified: 2026-12-02T20:06:23.739Z
---

The user said on 2026-12-03 that they have no live LPHP site.

**Why:** it decides whether LYNX must match LPHP's stored users and password hashes.

**How to apply:** design authentication (and other stored data) around LPHP's behaviour, with fresh tables; no migration or legacy-hash support is needed.
