---
name: fix
description: Resolve blocking review findings or failed checks with a targeted change.
---
# Fix

1. Reproduce each finding or failure, or say why it cannot be reproduced.
2. Find the cause. Repair that, not the symptom.
3. Keep the change as small as possible and inside the approved plan. If the plan is wrong, stop and say so.
4. Add a test for what went wrong.
5. Do not silence the check, weaken the test or hide the error.

If a finding is mistaken, leave the code alone and show the evidence. Somebody independent decides.

Hand in a summary that goes through the findings one by one, by their ids (`F-2`) where the runtime gave them: what you changed, or why not.
