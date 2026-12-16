# Benchmark

Measured on 16 December 2026 on a Mac (Apple M1, 8 GB), release build. **Not measured on a Raspberry Pi
or on Linux yet.** The agents were scripted and Telegram was imitated on the same machine, so network and model time
are not included.

## Coordinator

| Measure | Goal | Result |
|---|---|---|
| Memory when idle, no agents running | 40 MB, better 20 MB | 7.0 MB |
| CPU when idle, over 5 minutes | below 1 % of one core | 0.1 % |
| Start until ready (10 starts) | below 1 s | median 15 ms, worst 15 ms |
| Program size | below 30 MB | 10.9 MB |
| Message to first answer, four agents, 1,500 messages | 95 % below 100 ms | median 5 ms, 95 % within 9 ms |
| Message until all four have answered | – | 95 % within 16 ms |
| `/stop` until all four agents were told (20 times) | – | worst 1 ms |
| CPU per agent turn | – | 2.8 ms |
| Database growth per turn, short messages | – | 1.9 KB |

Memory over 6,000 turns, with four agent processes open:

| Turns | 0 | 600 | 1,200 | 1,800 | 3,000 | 4,200 | 6,000 |
|---|---|---|---|---|---|---|---|
| MB | 7.0 | 10.8 | 11.7 | 12.3 | 12.3 | 12.3 | 12.3 |

It levels off, so there is no sign of a leak in this run. The run took seconds, not a day: the 24-hour test from the
plan is **still to be done**. `MEASURE_IDLE_SECS` and `MEASURE_ROUNDS` make the same measurement longer.

## Agent programs

These decide how much memory the machine needs. Measured 6 to 20 seconds after the handshake, without an account and
without a prompt, in three starts. Working agents will need more.

| Program | Memory | Ready after |
|---|---|---|
| Codex 0.174.0, `codex app-server` | 54 MB | 0.3 s |
| OpenCode 1.19.4, `opencode acp` | 274 to 835 MB | 0.5 to 0.7 s |
| Claude, AGY | not measured, not installed in a usable version | |

This is why idle agents are closed after `idle_timeout_secs`. On a machine with 4 GB or less, start with
`max_live_processes = 2`.

## Repeat

```bash
cargo build --release --example fake_agent && cargo test --release --test measure -- --ignored --nocapture
```
