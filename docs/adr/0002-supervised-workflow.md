# ADR 0002: a supervised mode with an independent quality audit

Accepted, 19 December 2026.

## The problem

The owner used to carry the work between agents by hand: one agent plans, another judges the plan and writes a better
prompt, the first one implements, the second one reviews the result, finds what is missing and asks for a last audit,
and so on until the work is good enough. ClawMesh already automates most of this for `full` jobs: a plan, an
independent plan review, the owner's approval, an implementer, an independent code review of the exact commit, the
project's checks and bounded repairs. What is missing is the last step: an independent look at the finished change
**together with the evidence**, against every acceptance criterion of the plan, after the checks have run. And findings
of an earlier round can disappear from a later report without anybody saying that they were fixed.

## Decision

**A fifth mode, `supervised`, with one more stage, `quality_audit`, between the checks and everything after them.** The
runtime, not a model, decides whether the job may go on. Nothing else changes for `quick`, `full`, `council` and
`research`.

```mermaid
flowchart LR
    P[Plan] --> PR[Plan review] --> A{Owner approves the plan}
    A --> I[Implement] --> CR[Code review] --> T[Checks] --> QA[Quality audit]
    QA -->|blocking| R[Repair by the lead and a writer] --> CR
    T -->|failed| R
    QA -->|passed| G{Owner approves the push} --> CI[CI] --> M{Owner approves the merge}
```

- The audit is done by a **quality auditor**, a read-only role with a session of its own (lane `audit`), so that an agent
  that reviewed the code does not remember having approved it. It is chosen from `auditor_priority`: first an agent that
  neither wrote nor reviewed the commit, then one that did not write it, then anybody, which counts as weak.
- An audit belongs to a **quality subject**: the full commit id and a digest of the current plan, the required checks
  and every check run the auditor was shown. If the commit, the plan, the list of required checks or any run changes,
  the audit does not count any more, and the auditor is asked again.
- The auditor hands in a structured `audit`: one entry of coverage for **every** acceptance criterion of the plan, by its
  number (`AC-1`, `AC-2`, … in the order of the plan), findings with the usual four severities, what it could not check,
  and a disposition of every finding that is still open from earlier rounds. The runtime refuses a report that skips or
  invents a criterion, names a check that did not pass on this commit, names an id the runtime did not give, or leaves
  out an open finding.
- Every blocking finding of a code review or an audit of the job gets an id, `F-1`, `F-2`, … in the order it was
  stored. It stays open until a later audit by an agent that did not write the commit says `fixed` or `invalid`, and
  it cannot be `fixed` in the commit it was found in. An author's word does not close it; what only an author called
  fixed is shown to the owner as open. A finding of a code review that the owner accepted is closed, but keeps its id,
  so that ids never shift. A finding reported again with the same path and summary keeps its id and is open again.
  A finding marked `still_open` is the same problem as the finding itself, so the job stops if it comes back after a
  repair. Findings of a plan review are not in the list: they are settled by the next plan.
- In a supervised job the code reviewer is shown the open findings of earlier rounds by id, not those about the commit
  it reviews, and `/findings` lists them all for the owner.
- `gap` and `not_run` block, like a major finding. `external_pending` (something only a person, a provider or a real
  environment can show) does not block the technical work, but it is shown as not verified in the question about the
  push, in the pull request and in the final report. Nothing is ever called ready for production.
- A blocking audit leads into the same bounded repair as a blocking code review, and counts against the same
  `max_repair_rounds`. After the repair the new commit is reviewed, checked and audited again from the start.
- **The owner cannot wave a blocking audit through.** The owner's "accept anyway" applies to an audit only when the sole
  problem is that nobody but an author of the commit could audit it. When the repairs are used up the job stops, and
  `/retry` gives it one more round.
- In `supervised` jobs the push, the opening of the pull request and the merge also require the audit, at the moment
  they are decided and again at the moment they are done. The approvals of push and merge include the quality subject.

## What the proposal said, and what was built instead

The proposal (a design written from the public repository on the same day) was checked against the code. These parts
were changed to make the result smaller or safer.

| Proposed | Built | Why |
|---|---|---|
| A versioned `quality` contract inside the plan, with criterion ids, check mappings, risk categories and external decisions | Criterion ids taken from the position in `acceptance_criteria` of the stored plan (`AC-1` …) | A stored plan never changes, so the position is a stable id. No change of the plan format, no new hashes for old plans, no second list the owner has to read. Mappings to checks enforced nothing more, because every required check must pass before an audit anyway |
| Evidence references such as `check:123` | `checks`: names of required checks; the runtime refuses a name that did not pass on this commit | Names are what the owner configured. An agent cannot cite a run of another job or commit |
| A database table for findings with an open/fixed lifecycle | A ledger computed from the stored reviews and audits: every blocking finding gets a runtime id (`F-1` …) in the order it was stored; it is closed only by a later independent audit that says `fixed` or `invalid` with evidence | Artifacts are already immutable and few per job. No migration, no second state machine |
| A new report kind for the repair brief | The runtime's own description of the problem (failed checks, open findings with their ids) stays what the writer is given; the lead's diagnosis is added to it as data | The lead cannot leave out a finding, because it never writes the list |
| New check states `not_run`, `environment_error`, `cancelled` and new check metadata | The existing states. `error` (a check could not start) already stops the job instead of counting as a pass; a cancelled check is never recorded. A run with another command than the configured one counts as missing, and a commit that changes a script a check runs, or `.github/`, is pointed out to reviewers, auditor and owner | No migration. A run is identified by its start time in the quality subject |
| `require_distinct_auditor_from_code_reviewer`, `review_dimensions`, `allow_release_blocked_pr` | Not built | The choice of the auditor already prefers somebody else than the code reviewer. Release limitations are shown to the owner at the push question, which is the place to decide them |
| `/report` | Not built | `/status` and the final report already show it |
| A separate `auditor.md` role prompt | The reviewer's role prompt and a new skill, `quality-audit` | One fixed contract for all independent reviewers |
| Several skills (`repair-brief`, `regression-audit`, `production-readiness`) | Only `quality-audit` is new; `fix`, `code-review` and `plan` say more | Fewer overlapping checklists |
| A per-project mode | `default_mode` in a project | Small, and lets one important project use `supervised` while others stay `full` |

Kept from the proposal: one new mode instead of a configurable graph; the existing lead as the only coordinator; one
audit per commit and not one reviewer per dimension; the existing budgets of rounds and turns; no new dependency, service
or database table; no change of the existing modes.

## What was checked in the code before

- `jobs.mode`, `jobs.stage`, `tasks.role`, `tasks.stage`, `sessions.lane` and `artifacts.kind` have no `CHECK` in
  `0001_init.sql`, so the new values need no migration. A database of an earlier version keeps its jobs as they are.
- `reviewed()` in `advance.rs` returns *passed* as soon as the owner accepted a review, before it looks at the findings.
  That is right for the code review of the other modes, where "accept anyway" is a deliberate choice of the owner, so it
  stays. The audit has its own function that looks at blocking evidence first.
- A review that an agent delegates (`delegate_task` with role `code_reviewer`) is stored as evidence. An audit is
  accepted only from the task the workflow created, and `quality_auditor` cannot be delegated.
- The check `credentials` only warns. In a supervised job its result is part of what the auditor is shown and must judge.

## Milestones

1. **Mode and audit.** `Mode::Supervised`, `Stage::QualityAudit`, `Role::QualityAuditor`, `Lane::Audit`, the `audit`
   report, the quality subject, the workflow and every action that publishes, `/audit`, the skill, property and walk
   tests.
2. **Ledger and provenance.** Finding ids, dispositions that are checked, the description of a repair with ids, check
   runs bound to the configured command, a warning when a commit changes a file that a check runs.
3. **Prompts and a whole job.** Plan, review and fix instructions for supervised jobs, `/findings`, and a scripted job
   through the real program in which the first plan review and the first audit find something.

Each milestone ends with `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, the long random walks,
an independent review of the diff and a commit.

## Not part of this

- Isolation of agents from the service by the operating system. A supervised job is not safer against an agent whose own
  sandbox fails; see [security](../security.md).
- Tests with real accounts, a real Telegram group, a real GitHub repository and long runs on hardware. They remain open in
  [verification](../verification.md).
- A standalone audit of an existing pull request, several specialised auditors, mutation testing, cost counting.
