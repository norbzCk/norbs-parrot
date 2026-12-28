---
name: fix-failing-test
description: Diagnose and fix a failing test without weakening it.
---
Reproduce the failure first, then fix the underlying cause.

Steps:
1. Run the failing test and read the full error.
2. Inspect the code path and recent changes.
3. Make the smallest correct fix; do not delete or skip assertions.
4. Re-run the test (and related tests) and summarize the cause.
