# Benchmark

Measured on 16 December 2026 on a Mac (Apple M1, 8 GB), release build. **Not measured on a Raspberry Pi or on Linux
yet.** The agents were scripted and Telegram was imitated on the same machine, so the time of networks and models is not
included.

## The service

| Measure | Goal | Result |
|---|---|---|
| Memory when idle, no agents running | 10 to 30 MB | 7.2 MB |
| CPU when idle, over 5 minutes | below 1 % of one core | 0.17 % |
| Start until ready, 10 starts | – | median 6 ms, worst 19 ms |
| Program size | – | 11.4 MB |
| Message in a topic until the agent has it, 200 times | – | median 1 ms, 95 % within 2 ms |
| Answer of an agent until it is posted, 200 times | – | median 30 ms, 95 % within 32 ms |
| `/cancel` until the agent was told, 20 times | – | median 1 ms, worst 1 ms |
| CPU for one job, from the message to the checked commit | – | 61 ms |
| Database for one job | – | 39 KB |

Memory over 200 jobs, two at a time, four agent turns each:

| Jobs | 0 | 20 | 60 | 100 | 120 | 160 | 200 |
|---|---|---|---|---|---|---|---|
| MB | 7.2 | 11.6 | 12.5 | 13.3 | 13.6 | 13.6 | 13.5 |

It levels off, so there is no sign of a leak in this run. The run took two minutes, not a day: **a long test is still to
be done.** `MEASURE_IDLE_SECS` and `MEASURE_JOBS` make the same measurement longer.

## Agent programs

These decide how much memory the machine needs. Measured 6 to 20 seconds after the handshake, without an account and
without a prompt, in three starts. Working agents will need more.

| Program | Memory | Ready after |
|---|---|---|
| Codex 0.174.0, `codex app-server` | 54 MB | 0.3 s |
| OpenCode 1.19.4, `opencode acp` | 274 to 835 MB | 0.5 to 0.7 s |
| Claude, AGY | not measured, not installed in a usable version | |

This is why idle agents are closed after `idle_session_seconds`. On a machine with 4 GB or less, start with
`max_active_turns = 2`. Builds and tests of your project come on top.

The other way to connect the agents was not measured, because it was ruled out before that, see [ADR
0001](adr/0001-agent-integration.md).

## Repeat

```bash
cargo build --release --example fake_agent && cargo test --release --test measure -- --ignored --nocapture
```
