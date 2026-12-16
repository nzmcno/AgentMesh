# ADR 001: one Rust process with a SQLite queue

Accepted, 16 December 2026. The choice of Rust was given; this records how it is used.

## Decision

```text
 Telegram ──poll──▶ receiver ──bounded──▶ coordinator ──▶ worker per session ──▶ agent process
     ▲                 │ /stop: cancels at once ────────────▲        │
     │                 ▼                                             │ events (bounded)
     └──── outbox ◀── SQLite (one thread) ◀── flow.rs ◀──────────────┘
```

1. **All decisions are one synchronous state machine** (`flow.rs`) that runs inside a database transaction. Routing,
   budgets, votes and reviews either happen completely or not at all. What cannot happen in a transaction, such as
   starting a process, is returned as an effect.
2. **The database is the message bus.** One `deliveries` table holds the turns agents still have to do and the posts
   Telegram still has to get. Agents never learn anything by reading Telegram.
3. **One coordinator task** owns all running work, so there are no locks around it. It never waits for an agent or for
   Telegram.
4. **`/stop` has its own path.** The receiver cancels running turns before the coordinator or the database is involved.
5. **An agent process is a cache.** It is started for a turn and closed when idle. What lasts is the runtime's own
   session id, stored as soon as it is known.
6. **Two protocol clients, no adapter framework:** ACP through the official SDK, Codex natively. They share the worker
   loop and the process handling.

## Consequences

- **Nothing that may have had an effect is repeated.** A turn is repeated only if the prompt was not sent yet. After a
  crash it is reported as interrupted. The owner sometimes has to ask again; the same command is never run twice.
- **Loops end.** Each owner request has one budget for turns and time, shared by everything that follows from it, and
  messages carry a generation count. Text repeated word for word is dropped.
- **Votes belong to a text.** A changed proposal is a new version and starts a new vote. An approved decision changes
  nothing by itself; building it is a separate `/implement`.
- **Writing happens in a Git worktree** on its own branch. Merging is left to the owner. How several agents share a
  piece of work is in [ADR 002](adr-002-rooms-and-shared-work.md).
- **One database thread** handles every transaction in turn. That is enough for a chat with a few agents, see the
  measured delay in the [benchmark](benchmark.md), and would not be for many busy groups.

## Rejected

| Alternative | Reason |
|---|---|
| Forking an existing bridge | See the [research report](research.md): missing license, lost events or no permission checks |
| teloxide's dispatcher | Only `teloxide-core` is needed. The offset has to move after the update was stored, which the dispatcher does not offer |
| Telegram as the bus between agents | Depends on bots seeing each other's messages, loses messages, cannot limit loops |
| MCP tools for agent actions | A fenced JSON block at the end of a reply works with all four runtimes and needs no extra process. Can be added later |
| A process per agent that always runs | Costs memory while nobody is asking, see the [benchmark](benchmark.md) |

## Dependencies

`tokio`, `teloxide-core` (Rustls), `rusqlite` (bundled SQLite), `agent-client-protocol`, `serde`, `toml`, `tracing`,
`jiff` (time zones for schedules), `nix` (signals), `sha2`, `uuid`, `anyhow`. `unsafe` code is forbidden in this crate.
