---
name: no-touch-dev-db
description: never touch the user's dev database or installed DB servers; run smoke tests in a scratch folder
metadata:
  type: feedback
---

Never read or write `system/app.db` (the user's dev database) or the installed database servers (services `mysql`, `postgresql-x64-18`). So `LYNX_TEST_POSTGRES_URL` and `LYNX_TEST_MYSQL_URL` tests are not run; say so in each report.

**Why:** the user's own data lives there, and the servers are theirs.

**How to apply:** smoke-test the binary with `LYNX_BASE` set to a scratch folder under `E:/ClaudeTemp/lynx/tmp` (copy `config/` in), stop only the PIDs started, and delete the folder afterwards. See [[storage-location]].
