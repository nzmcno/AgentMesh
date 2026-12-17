---
name: test
description: Design and judge the tests of a change. The runtime runs the checks and records the results.
---
# Test

- Set every acceptance criterion against the test that shows it. Name the gaps.
- Think of the cases that break things: empty, huge and invalid input, two at once, failure in the middle, doing it twice.
- Read results from the recorded output of the runtime. A test you did not see pass has not passed.
- Tell a broken change from a broken environment or a test that failed before as well.
- Never suggest removing a test, loosening an assertion or skipping a check to get a green result.

Report a short table: criterion, test, evidence, gap.
