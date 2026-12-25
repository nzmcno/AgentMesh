# Architecture

One process, one crate, one SQLite file. Read this before the code.

```mermaid
flowchart TB
    TG["Telegram"]
    RX["telegram/receive<br/>who may write, what is it"]
    CO["orchestration/coordinator<br/>the only owner of running work"]
    EN["orchestration: Engine<br/>all decisions, no waiting"]
    WF["domain/workflow<br/>what follows from the evidence"]
    DB[("storage<br/>one thread, SQLite")]
    TX["telegram/send<br/>the outbox"]
    SE["sessions, agents<br/>processes and protocols"]
    GI["workspace, verification<br/>Git, checks, GitHub"]
    MC["messaging/mcp<br/>tools of the agents"]
    TG --> RX --> CO
    CO -->|"in one transaction"| EN
    EN --> WF
    EN <--> DB
    DB --> TX --> TG
    CO <-->|"turns, events"| SE
    CO <-->|"actions, results"| GI
    SE -.->|"starts"| MC
    MC -->|"calls"| CO
```

## The five ideas

1. **Decisions are synchronous and happen in a transaction.** `Engine` gets an event, changes rows and returns what has
   to be started. It never waits for an agent, Git or Telegram. So a change and everything it causes are stored together
   or not at all.
2. **`workflow::next` is a pure function.** It gets the facts about the current plan and the current commit, and says
   what comes next: wait, go to a stage, ask the owner, finish. Property tests show that it skips no evidence and cannot
   run in a circle. Nothing else moves a job forward.
3. **Evidence belongs to a revision.** A plan review is stored for `plan:v2`, a code review and a check for a full
   commit id, an approval for a hash of exactly what was asked. If the revision changes, nothing has to be deleted: the
   old rows simply do not match any more.
4. **Effects outside are written down before they happen.** A push, a pull request, a merge or a new topic is a row
   first, then it is done, then its result is stored. After a crash the row is still there, and the program looks at
   what is true before it does anything again.
5. **An agent process is a cache.** It is started for a turn and closed when it is idle. What lasts is the id of its
   session and the state of the job in the database. If a session is gone, a new one gets the plan, the reviews and the
   last messages.

## What happens with a message

1. `receive` drops everything that is not from an owner in an allowed group, without an answer.
2. The update number is stored in the same transaction as its effect. The same update twice has one effect.
3. In General it creates a job and a row for its topic. **No agent starts before the topic exists.** Telegram is told
   that it may forget an update only after that. If it cannot be stored, it is fetched again.
4. `sendMessage` and `createForumTopic` have no key against repetition. If an answer gets lost, a message is sent again
   and may appear twice, and for a topic you are asked.
5. The engine plans tasks; the coordinator starts as many turns as the limits allow, one for each job in turn.

## Jobs, stages and tasks

| | Values |
|---|---|
| State of a job | creating topic, queued, running, waiting for approval, paused, blocked, cancelling, cancelled, failed, done |
| Stage | plan, plan review, implement, code review, test, quality audit (only `supervised`), repair, PR, CI, merge, report |
| Outcome | research complete, local complete, PR ready, merged |
| Task | One piece of work for one agent: from the workflow, from the owner or from another agent |

A job has a version that every change must know (`a_stale_copy_cannot_be_saved`), and a number for its lead, which grows
with each change of the lead. Calls of a former lead are refused.

**One writer at a time.** The writer works in the folder of the job, a Git worktree on `job/J-00012`. Readers get
another folder that shows one commit, and checks a third one that is made for each run. If a reader changes a file
there, its result does not count. The program makes the commits itself; agents do not have to.

**What a writer left is never lost or built on blindly.** The job remembers whose changes lie in its folder and are not
committed (`left_by`). If that writer was interrupted, or its work could not be committed, or somebody else is to write
next, the program looks at the folder first. If nothing has changed, the work starts. Otherwise you are asked whether to
go on from there or to discard it.

**A plan with several parts is done only with all of them.** A part that failed is done again after `/retry`; those that
are done are not repeated.

**One job cannot stop the others.** What is done for several jobs in one transaction has a savepoint for each. If one
fails, it is undone and that job stops with a message.

## Tools for agents

`clawmesh mcp` is started by the agent and only connects its standard streams to a local socket of the service. Each
agent process gets its own random secret. From this secret the service knows the job, the agent and its current task;
the agent cannot say who it is. The ten tools: `list_agents`, `delegate_task`, `send_message`, `get_task_status`,
`read_inbox`, `report_result`, `propose_transition`, `request_approval`, `list_skills`, `load_skill`. There is none to
run something, to read files, or to change the state.

For an agent without MCP, one ```` ```clawmesh ```` block at the end of its reply is read by the same code with the same
rules. A block anywhere else is only text.

## Where things are

| Folder | Contains |
|---|---|
| `src/domain/` | Ids, states, roles, the forms of evidence, the workflow. No input or output |
| `src/orchestration/` | `owner.rs` what you write, `turns.rs` tasks and turns, `calls.rs` tools, `gates.rs` questions, `advance.rs` the way of a job, `quality.rs` the audit of a supervised job, `actions.rs` Git and GitHub steps, `prompts.rs`, `views.rs`, `coordinator.rs` the event loop |
| `src/agents/` | The contract, ACP, Codex, child processes, which agents can be used |
| `src/sessions/` | Which process belongs to which job and task, limits, secrets for the tools |
| `src/messaging/` | The tools and their MCP server |
| `src/telegram/` | Receiving and sending |
| `src/storage/` | Tables and queries. The list of tables is in `migrations/` |
| `src/policy/` | What agents may do without asking, the choices of each question |
| `src/workspace/`, `src/verification/` | Git, checks, pull requests |
| `src/skills/`, `skills/`, `prompts/` | Skills and the fixed instructions for each role |

## How it is tested

| Tests | Show |
|---|---|
| Beside the code in `src/` | Single parts. Property tests for the workflow |
| `src/orchestration/tests.rs`, `tests/trouble.rs` beside it | The engine with a real database, without processes: rules of the jobs, and what happens when something goes wrong |
| `src/orchestration/tests/walk.rs` | Jobs on random ways through failures, restarts, commands and questions. None waits for something that nobody will bring, and each can still be brought to its end |
| `tests/integration/` | The real program with scripted agents, imitations of Telegram and `gh`, and real Git. It is also killed at random moments |
| `tests/e2e/offline/` | Only on request: the real programs of Codex and OpenCode with an imitation of their model, without an account |
| `tests/e2e/accounts.rs`, `tests/measure.rs` | Only on request: real agents with your accounts, and the [benchmark](benchmark.md) |

[Verification](verification.md) says which test stands for which rule.

## Differences from the specification this was built from

| Planned | Built | Why |
|---|---|---|
| A library for all agents, if it passes | The official SDK and a client for Codex | [ADR 0001](adr/0001-agent-integration.md) |
| An MCP library | Our own small server | The same |
| Commands and rendering in `telegram/` | In `orchestration/` | They need the state of the job, and a command is the same from the command line |
| Independent worktrees for writers at the same time | One writer for each job | It is left out until conflicts are handled well |
| Windows | Linux and macOS | Process groups and the local socket are Unix |
| A quality contract inside the plan, and a table of findings | Criteria numbered by their place in the plan, findings numbered by the runtime | [ADR 0002](adr/0002-supervised-workflow.md) |
