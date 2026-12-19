---
name: lynx-step-workflow
description: how LYNX work proceeds step by step, and the full check chain run before each report
metadata:
  type: project
---

LYNX is a Rust port of LPHP (`e:\LYNX`; LPHP clone at `E:\ClaudeTemp\lynx\lphp-src`). The user said "go, step by step all": work through the "Not built" table in `docs/architecture.md` one item at a time. Each step ends with a report, a small suggested commit message and a "what next" ([[say-what-next]]); the user replies "go" to take the suggestion.

**Check chain** (long runs in the background; `cargo test --workspace` stops at the first failing binary, so rerun everything after a fix):
- `source scripts/env.sh; export CARGO_INCREMENTAL=0 CARGO_TARGET_DIR=E:/ClaudeTemp/lynx/target`, cargo with `--offline -j 4`
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace` (sum the "test result" lines; 691 passed at 2026-12-19)
- `cargo audit` (expect only 3 yanked `serde`, `serde_core`, `serde_derive` 1.0.229)
- `git ls-files --eol | grep crlf` (only `benchmarks/reports/2026-12-03-raw-http.md`), `git diff --stat Cargo.lock`, `df -h /e`

**Editing:** files are LF; write with Python `newline='\n'`. LPHP has no equivalent for many features (cache tags, webhooks out, storage commands); say so in the docs "Differences from LPHP".

**Done by 2026-12-12 (see git log):** SQLite rebuild, `auth.social_user`, lettre update, webhook fan-out, two-factor events, cache tags and guard, queue `file`/`memory` stores and scheduler file locks, models (text ids, `insert_many`), S3 content types and `storage:*` commands, signed temporary URLs for a local disk (`storage.temporary_path`, 2026-12-19). On 2026-12-19 the work moved to a Linux box with rustup in `~/.cargo` (no E: drive; plain `source ~/.cargo/env`, online). Streaming `Disk::reader`/`writer` (S3 ranges + multipart) done 2026-12-19. HTTP streaming (`Route::stream_body`, `Response::streamed`, `store_stream`) done 2026-12-19. Byte ranges for `storage.file` (`Reader::range`, 206/416) done 2026-12-19. `X-Forwarded-Host` for the CSRF origin check done 2026-12-19 (`X-Forwarded-Prefix` stays unsupported by design). Next suggested: another "Not built" row (e.g. compression, TLS).
