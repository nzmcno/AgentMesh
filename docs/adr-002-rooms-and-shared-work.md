# ADR 002: separate rooms, shared work and helpers

Accepted, 16 December 2026.

## Why

- Two agents that talk to each other fill a chat within minutes, and the person in it gets lost.
- One agent wrote code and the others reviewed it. They could not share out a larger job and work at the same time.
- A task could only be started from Telegram.

## Decision

### 1. Three rooms

| Room | Who reads it | What is in it |
|---|---|---|
| **Main** | You | What you ask, what the agents answer **you**, plans, progress, results, approvals |
| **Inner** (optional) | You, if you like | Everything the agents say to each other, in full |
| **Reports** (optional) | You, when you were away | Every four hours: what was done, decided, left open. Nothing if nothing happened |

Without an inner room everything stays in the main room, as before. A room is a group, a channel or a topic. The inner
and the reports room only show; what is written there is ignored.

The room follows from who a message is for, never from its length or from a guess by an AI. Text that only accompanies a
question to another agent counts as inner, because the real answer to you follows.

### 2. Main agents and helpers

- Each AI you connect has **one main agent** for a project. It talks to you and to the other main agents. One AI is
  enough to start, up to four work together.
- `/work <goal>`: the main agents say how they would share the job, one of them, the lead, writes the plan, and each
  part is done by a **helper**. A helper is a second session of the same program, in its own copy of the repository.
- **One helper for each AI and project at a time.** More parts for the same AI wait in line. Helpers may not start
  helpers.
- The main agent stays free while its helper works. One slot is always kept for main agents.

### 3. Waiting for each other

| Who waits | For what |
|---|---|
| A part with `after` | Until those parts are merged. It starts from their result |
| A helper that asked another agent | Until the answer is there. Then it continues in the same session |
| A finished part | Until another AI has reviewed it, and until no other part is being merged |
| A part for a busy AI | Until its helper is free |
| The final check | Until every part has ended |

Nobody waits with a running process. Waiting is a row in the database, so it survives a restart.

If a helper stops, for example at a usage limit, another AI takes over its folder. If the service was restarted, the
same helper looks at what is there and goes on, once.

### 4. One branch comes out

Each part has its own branch and worktree. A finished part is merged into one branch for the whole job. If that
conflicts, the helper of the later part resolves it in its own copy. At the end the lead runs the tests on the whole and
writes to you. **Merging into your branch stays your decision.**

### 5. Starting work from the computer

`team say "<text>"` does the same as writing in the group, for scripts and timers. `team watch` shows the rooms in a
terminal. The text is also posted in the main room, so nothing starts unseen.

**Approvals stay in Telegram.** The agents run under the same user account as the command line. If `team` could approve
something, an agent could approve its own request.

## Is this the A2A protocol?

The idea is the same, the wire format is not. [A2A](https://a2a-protocol.org) connects agents that run as web services.
Our agents are programs on one computer that use your subscriptions and speak ACP or Codex's own protocol.

| A2A | Here |
|---|---|
| Agent card | The list of agents in every prompt: name, `about`, whether it may change files |
| Message, task | The same, stored in SQLite |
| `working`, `input-required`, `completed`, `failed` | Working, waits for an answer, done, failed |
| Notifications | A message starts the turn of whoever it is for. Nobody polls |

A real A2A endpoint would need an open port and its own sign-in. It can be added in front of the same tables if agents
on other computers should take part.

## Rejected

| Alternative | Reason |
|---|---|
| An AI decides what is important enough for you | Costs a turn for every message and hides things by mistake |
| Helpers without a limit | Every helper uses up a plan. One for each AI and project keeps that visible |
| All helpers in one folder | They overwrite each other's files and test half-finished code |
| A button before a plan starts | `/work` already is your request. The plan is shown, `/stop` ends it, commands still ask |
