---
name: merge-check
description: Go through the checklist before a merge. Advice only; the runtime decides and merges.
---
# Merge check

Look at these points and name every one that does not hold or that you cannot tell:

- The change does what the approved plan says, and nothing else.
- The latest review belongs to the current commit and has no open blocker or major finding.
- Every required check passed for the current commit.
- The pull request goes to the right branch, shows the current commit and is green.
- Old data, interfaces and rollback are dealt with.
- No credential and no private data is in the diff.

Never run a merge, change protection rules or ask somebody to skip a point.
