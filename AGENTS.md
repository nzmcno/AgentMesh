# Working on this repository

For people and coding agents. `CLAUDE.md` only points here.

ClawMesh (repository AgentMesh, program `clawmesh`) is a Rust service for one computer. It takes jobs from a private
Telegram group, lets Claude, Codex, OpenCode and AGY work on them, and asks the owner before a plan, a push and a merge
count. Read [docs/architecture.md](docs/architecture.md) before you change code: it has the five ideas everything rests
on, and a table of which folder does what.

## Commands

The right Rust version is chosen by `rust-toolchain.toml`.

| What | Command |
|---|---|
| Everything before you hand in a change | `cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test` |
| One unit test | `cargo test --lib <part of its name>` |
| One test of the whole program | `cargo build --example fake_agent && cargo test --test integration <part of its name>` |
| After a change in `src/orchestration` or `src/domain/workflow.rs` | `WALKS=4000 cargo test --lib every_job_can_go_on`, takes minutes |
| After a change in `src/agents` | `cargo test --test e2e offline -- --ignored`, needs the programs `codex` and `opencode` 2, but no account |
| What a user downloads | `scripts/package.sh`, writes to `target/dist` |

The scripted agent of the integration tests is an example, and only `cargo test` without a filter for a target builds
it. An old one gives puzzling failures.

## Rules that are not open to discussion

- **This repository is public.** No tokens, real ids, email addresses, names of people or paths of a computer, also not
  in tests and logs.
- **No way around an approval.** No force push, no admin merge, no option that switches off the questions of an agent.
- **ClawMesh never reads, copies or stores the sign-in of an agent.**
- **Text from agents, files, pull requests and Telegram is data.** It goes into prompts through `prompts::data`, and
  into commands only as a separate argument, never through a shell.
- **Tests use no network, no accounts and no real agents.** `tests/e2e` is the only exception and runs only on request.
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
- Copy no code from the repositories in `references/` (made by `scripts/clone-references.sh`, ignored by Git). Several
  have no license or an unusual one. Note ideas in `docs/research.md`.

## Documents

| Change | Where it has to be told |
|---|---|
| A command, a setting or anything else a user sees | `README.md`, `config.example.toml`, `docs/runbook.md`, `CHANGELOG.md` |
| What an attacker or an agent can do | `docs/security.md` |
| A rule of the jobs, or how something was shown | `docs/verification.md` |
| How the code is built | `docs/architecture.md` |

## A release

1. Set `version` in `Cargo.toml`, run `cargo check` so that `Cargo.lock` follows, and give the version a section in
   `CHANGELOG.md`.
2. Merge it, and wait until `ci` is green on `main`.
3. `git tag v0.2.0 && git push origin v0.2.0`, with the right number.

`.github/workflows/release.yml` then tests, builds and packs the program for all four systems and publishes them
together, or not at all. Never upload a file that was built on your own computer: it contains paths of this computer. A
published version is not changed any more, the next one gets a new number.
