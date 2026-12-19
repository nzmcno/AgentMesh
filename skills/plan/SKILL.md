---
name: plan
description: Turn a task into the simplest correct plan, with acceptance criteria, risks and tests. Use before any code is changed.
---
# Plan

Read the task, the rules of the repository (AGENTS.md, CLAUDE.md, README) and the code it touches. Change nothing.

1. Say what the problem is. Find its cause in the code before you design a cure.
2. List what you assume. Ask the owner only about what you cannot find out and what would change the plan.
3. Compare at least two ways. Take the simplest one that is correct. Reuse what the repository already has; avoid new dependencies, new layers and unrelated clean-up.
4. Name the files that will change. Check old data, public interfaces and other callers that could break.
5. Write acceptance criteria that somebody else can check, one thing each, and the tests that show them. In a supervised job each one is audited by its place in the list (`AC-1`, `AC-2` …); say which ones only a person or a real environment can confirm.
6. Name the risks: concurrency, security, data loss, migration. Say how to undo the change.

Hand in the plan as a structured result. If the work needs more than one writer, add `assignments`; they run one after the other. Most work needs one.
