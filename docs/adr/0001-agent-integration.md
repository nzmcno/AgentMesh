# ADR 0001: how the agents are connected

Accepted, 16 December 2026.

## Decision

**Claude, OpenCode and AGY through the official Agent Client Protocol SDK. Codex through its own App Server.** One small
contract in `src/agents/mod.rs` hides the difference. Tools are offered to all of them by one small MCP server of our
own.

| Agent | Started as | Protocol | Native resume | Tools over MCP |
|---|---|---|---|---|
| Claude | `claude-agent-acp` | ACP v1 | `session/resume` or `session/load` | Yes, passed with the session |
| Codex | `codex app-server` | JSON-RPC over stdio | `thread/resume` | Yes, in the `config` of the thread |
| OpenCode | `opencode acp` | ACP v1 | `session/resume` | Yes, passed with the session |
| AGY | `agy acp` | ACP v1 | If it offers it | Not stated by Google, so off. It uses the block at the end of a reply |

Pinned: `agent-client-protocol` 5.9.0 (Apache-2.0).

## The two candidates

**Option A** was a ready library for all four: [Saddler](https://docs.rs/saddler) 0.3.0, compared with
[HarnessMux](https://docs.rs/harnessmux) 0.6.3. **Option B** was the official SDK plus a native client for Codex. The
source of all three was read, at the commits in [reference-lock.tsv](../reference-lock.tsv). Saddler was not run,
because it already failed a hard gate in its source.

### Hard gates

| Gate | Saddler | Official SDK and App Server |
|---|---|---|
| No copying of credentials | **Failed.** It runs Codex in a home folder of its own, copies `auth.json` there before each start, and writes a renewed token back (`seed_auth_from`). It also has a function that returns the content of this file | Passed. The program is started and finds its own sign-in |
| Safe handling of permissions | Not judged further | Passed with scripted agents |
| Sessions of jobs kept apart | Not judged further | Passed with scripted agents |
| Clean end of child processes | Not judged further | Passed, with grandchildren and programs that ignore SIGTERM |
| Valid license | MIT or Apache-2.0 | Apache-2.0 |
| All four connect with an approved sign-in | Not tested | **Open.** Needs the owner's accounts |

An option that fails a hard gate cannot win by its other scores, so Saddler is out. Other reasons against it: agents
inherit the environment of the service except for a list of names, every turn starts a new process, and the first
version was published a week before this decision.

HarnessMux (MIT) is closer to what is needed, but it brings its own process that owns the agents and their sockets,
changes incompatibly every few weeks, and marks its OpenCode support as not live. Its list of mode names was a useful
check for ours.

### Weighted criteria

0 to 5, only where there is evidence. Nothing is added up, because the most important line is open.

| Criterion | Weight | Option B | Evidence |
|---|---:|---|---|
| All four with permitted sign-in | 25 | open | Codex 0.174.0 and OpenCode 2.4.5 do whole jobs as real programs, with an imitation of their model. Claude and AGY are open |
| Sessions and crashes | 20 | 4 | `idle_agents_are_closed_and_their_session_continues_later`, `a_job_survives_a_crash_at_any_moment`, with scripted agents |
| Permissions and isolation | 20 | 3 | `a_permission_is_given_once_by_the_owner_for_one_thing`, `readers_are_refused_edits_without_a_question`. No sandbox of our own |
| Delegation and events | 15 | 4 | `agents_ask_each_other_and_the_topic_stays_readable`, over the real MCP bridge |
| Maintenance and licenses | 10 | 4 | Official SDK with 7.8 million downloads; `cargo audit` finds no vulnerability |
| Resources and size | 10 | 5 | About 2,400 lines with tests for both clients, processes and sessions, see the [benchmark](../benchmark.md) |

## What was run

Without an account, with an empty home folder and an imitation of the model on the same computer:

```text
$ clawmesh doctor --online
ok      Codex: codex-cli 0.174.0; App Server; no OpenAI sign-in needed
ok      OpenCode: opencode v2.4.5; ACP v1, session continuity: resume; sign-in is checked at the first turn
```

`tests/e2e/offline` runs both programs: sessions before and after a restart, our tools, permissions, reading turns,
cancelling, limits, a killed service, and two whole jobs up to the merge in which one writes and the other reviews.
OpenCode 1.19.4 is refused, as it should be.

The programs behaved differently from what their source suggested in five places. They are fixed and listed in
[research](../research.md#behaviour-that-shaped-the-code).

AGY 1.4.8 is installed on the development machine but has no `acp` command; it came with 1.5.0.

**Still to do, with accounts:** `tests/e2e/accounts.rs` starts a session, asks a second question, restarts the process
and continues, calls a tool over MCP, tries to write in a read-only turn, and cancels. Its result for each program and
version belongs into this file.

## Claude and the terms of its plan

The adapter uses the sign-in of Claude Code. Anthropic's [legal
page](https://code.claude.com/docs/en/legal-and-compliance) describes the sign-in with a plan as meant for ordinary use
of Claude Code and its own apps, and asks developers who build on the Agent SDK to use API keys. It does not say how a
private program for one person is seen. **This is for the owner to decide:** use the plan, pass an API key with
`env_pass`, or switch Claude off. The rest of the program does not depend on Claude.

`claude -p` with its JSON stream would be an official way without the adapter. It was not built, because it would be a
third protocol, and because the question about the terms is the same.

## MCP without a library

The official Rust library for MCP was a candidate as well. The server here needs four methods over one local connection,
and its current release was newer than the minimum age that Cargo's settings on the development machine accept for new
dependencies. `src/messaging/mcp.rs` does it in under 300 lines, with tests for the handshake, the secret and the
bridge. If the server has to do more one day, the library is the better choice.

## Consequences

- Two protocols have to be kept working. In exchange, each agent is connected in the way its maker documents.
- A third kind of connection would be a new implementation of one trait with four functions.
- `strategy` in the configuration accepts only `official_acp_native`. There is no second way in the code.
