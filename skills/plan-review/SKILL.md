---
name: plan-review
description: Independently review a proposed implementation plan for correctness, scope and risks.
---
# Plan review

Read the task, the acceptance criteria, the conventions of the repository and the current plan. Do not edit files.

- Check the claims of the plan against the code. Do not trust its summary.
- Look for a simpler way, for duplicated logic and for work nobody asked for.
- Think through concurrency, failure in the middle, security, old data and callers outside the named files.
- Ask whether the acceptance criteria can be checked, and whether the planned tests would fail without the change.

Severity: `blocker` would do harm or miss the goal, `major` must be solved before work starts, `minor` and `suggestion` may wait. Every finding needs evidence, such as a file and line or a concrete sequence of events, and if possible a better way.

Hand in a structured review for exactly the revision you were given. Approve if nothing is blocker or major. Do not invent findings to look thorough.
