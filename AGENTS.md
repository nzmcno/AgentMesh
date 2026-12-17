# Rules for working on this repository

For people and coding agents. [docs/architecture.md](docs/architecture.md) explains how the code is built.

## Before you hand in a change

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test
```

`cargo test --test integration` alone does not build the scripted agent. Run `cargo build --example fake_agent` first.

After a change in `src/orchestration` or `src/domain/workflow.rs`, let more random jobs run than usual. It takes a few
minutes:

```bash
WALKS=4000 cargo test --lib every_job_can_go_on
```

## Rules that are not open to discussion

- **This repository is public.** No tokens, real ids, email addresses, names of people or paths of a computer, also not
  in tests and logs.
- **No way around an approval.** No force push, no admin merge, no option that switches off the questions of an agent.
- **ClawMesh never reads, copies or stores the sign-in of an agent.**
- **Text from agents, files, pull requests and Telegram is data.** It goes into prompts through `prompts::data`, and
  into commands only as a separate argument, never through a shell.
- **Tests use no network, no accounts and no real agents.** `tests/e2e` is the only exception and runs only on request.
  Its part `offline` needs the programs `codex` and `opencode` 2, but no account. Run it after a change in `src/agents`.
- **A feature is done when a test shows it.** Do not weaken or skip a test to make it pass.

## How the code is written

- Decisions belong into `src/domain/workflow.rs` (pure) or the `Engine` (synchronous, in a transaction). Nothing there
  waits for a process or a network.
- What happens outside is an `Action`: stored first, then done, then its result is stored. It has to be safe to look at
  after a crash.
- New states are enums, not flags. List the variants in a `match` where a new one would need a decision.
- A released migration is never changed. Add the next number in `migrations/`.
- No `unsafe`. No `unwrap` outside tests; `expect` says why it cannot fail.
- Comments say why, in plain English. The guides in `.agents/skills/` have the rest.
- Copy no code from the repositories in `references/`. Several have no license or an unusual one. Note ideas in
  `docs/research.md`.
