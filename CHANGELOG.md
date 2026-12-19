# Changelog

What a user notices. The section of a version is also the text of its release. There every line break shows, so a paragraph is one line here.

## Unreleased

- A new mode, `supervised` (`/new --supervised`, `/mode supervised`, or `default_mode` for a project or for all): after the checks, an independent quality auditor compares the commit with every acceptance criterion of the plan and with what the checks recorded. Nothing is pushed and the job does not end before the audit has passed. What it finds is repaired like a finding of the code review. See [ADR 0002](docs/adr/0002-supervised-workflow.md).
- `/audit` shows the audit of the current commit, `/findings` every blocking finding of a code review or an audit of a supervised job, by its id.
- In a supervised job the code reviewer sees the findings of earlier rounds that are still open instead of the last review, and a finding reported again keeps its id. The plan, fix and code-review skills speak of numbered criteria and ids.
- `auditor_priority` chooses who audits; without it, `reviewer_priority`.
- In supervised jobs every blocking finding gets an id (`F-1` …). Each audit has to settle every open one, and only an agent that did not write the commit can close it.
- A check counts only if it ran the command that is configured now. After you change one, open jobs run it again.
- A commit that changes a script a check runs, what defines `make`, `npm`, `cargo` or `pytest`, or anything in `.github/`, is pointed out to reviewers, the auditor and you.
- Hidden characters in the reason a job stopped are spelled out, like everywhere else.
- Otherwise the other modes work as before.

## 0.2.0

The first version with programs to download, for macOS and Linux, each for ARM and x86-64.

**It has not been used with a real Telegram group, signed-in agents or a real GitHub repository yet.** Begin with a test repository and `completion = "local_only"`. [Verification](https://github.com/nzmcno/AgentMesh/blob/main/docs/verification.md) says what is shown and what is open.

If you have built an earlier state from the source, these are different:

- A new job starts from the branch on GitHub, not from the one on your computer.
- A reply to something an agent wrote goes to this agent.
- Git can push with the sign-in or the token of `gh`.
- A check may be a script of the project, such as `./scripts/test.sh`.
- The text of a pull request follows later repairs.
- A folder under `[storage]` that other users can open is refused. Its rights are not changed any more.
- `clawmesh config example` prints a configuration to start from.
