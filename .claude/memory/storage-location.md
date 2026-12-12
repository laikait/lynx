---
name: storage-location
description: "All temp and build storage for LYNX work goes under E:\\ClaudeTemp, both Claude's files and Rust's"
metadata:
  node_type: memory
  type: feedback
  originSessionId: 603263a2-96d0-4a51-af37-e5a102b5a2f7
  modified: 2026-12-02T17:23:58.546Z
---

Use E:\ClaudeTemp for any storage needed during the work: my own temp files, clones and scripts, and Rust's (cargo home, target directory, compiler temp files). Do not use the C: scratchpad or system temp.

**Why:** the user asked for this explicitly on 2026-12-02.

**How to apply:** before running cargo, point CARGO_HOME, CARGO_TARGET_DIR, TEMP and TMP under E:\ClaudeTemp. Put clones and scratch files there instead of the session scratchpad.
