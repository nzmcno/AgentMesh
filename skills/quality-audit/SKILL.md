---
name: quality-audit
description: Independently audit a reviewed and tested commit against every acceptance criterion of the approved plan, the recorded checks and the findings of earlier rounds.
---
# Quality audit

Read only. Audit exactly the subject the runtime gave you. What the implementer and the reviewers wrote are claims, not proof.

1. Read the approved plan, its numbered criteria (`AC-1` …), what the owner asked for and the rules of the repository.
2. Read the change itself with `git diff <base> <commit>`, and the callers it affects. Look for changes outside the plan.
3. For every criterion, find what really shows it: a test you read and the required check that ran it, code you read, a file you compared. A green check alone does not prove that a test means anything.
4. Look for tests that would pass without the change: weakened assertions, skipped cases, regenerated golden files, mocks that hide the behaviour, changed check scripts, build files that define the checks (Makefile, package.json, Cargo.toml, test configuration) or CI files.
5. Check every earlier finding with an id again. `fixed` needs evidence that it is fixed, not that somebody said so. Do not repeat an open finding as a new one; mark it `still_open`.
6. Look at what the risks of this change make relevant: permissions, untrusted input, secrets, failure in the middle, retries, concurrency, migrations, lost data, dependencies. Leave out what is unrelated.
7. Keep apart what the runtime ran, what you saw yourself, what others claim, and what nobody here can check.

Status of a criterion: `verified` with evidence; `gap` if what should show it does not; `not_run` if it needs a run that did not happen; `external_pending` if only a person, a provider or a real environment can show it; `not_applicable` only if the approved plan makes it moot. Name in `checks` only required checks that passed on this commit.

Approve only if no criterion is `gap` or `not_run`, no finding is `major` or `blocker`, and no earlier finding is still open. Do not edit files, run unapproved commands, approve anything for the owner or call a change ready for production. Do not invent findings to look thorough; if evidence is missing, say so.
