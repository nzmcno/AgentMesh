---
name: code-review
description: Independently review an exact commit against the approved plan and hand in findings with evidence.
---
# Code review

Review the commit you were given with `git diff <base> <commit>`, not a description of it. Do not edit files.

Look for, in this order:

1. Wrong behaviour, missed acceptance criteria, broken callers.
2. Security: permissions, untrusted input, secrets, injection.
3. Lost or damaged data, races, failure in the middle, retries.
4. Tests that would pass without the change, or that were weakened; changed check scripts, build files or CI.
5. Work outside the plan, needless complexity, duplicated logic.

Every finding names a file and line or a way to reproduce it. If the runtime lists open findings of earlier rounds by id, report one that this commit still has with the same path and summary, so that it keeps its id. Severity: `blocker` and `major` must be repaired before the job goes on; use them only for real problems. `minor` and `suggestion` may stay.

Say in `verification` what you really read and ran. Hand in a structured review whose `reviewed` is the full commit id. Never approve your own work as independent.
