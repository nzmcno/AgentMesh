# Phase 0 research report

16 December 2026. Commits are pinned in [reference-lock.tsv](reference-lock.tsv); repeat the download with
`scripts/clone-references.sh`. It makes shallow clones into `references/` (ignored by Git, about 3 GB) and runs nothing
from them.

**How to read this.** The findings come from reading source code and tests. No reference project was built or started.
Claims marked *verified* were checked a second time in the source, or by running the installed program. No code was
copied from any repository.

37 of 38 repositories were available. `gergomiklos/heyagent` could not be cloned and was skipped.

## Result

| Question | Answer |
|---|---|
| Fork or reuse an existing Rust bridge? | No. `roy` has no license, `agentbridge` loses events and can deadlock, `openab` approves every permission request. Their ideas are used, their code is not. |
| ACP client | Official SDK `agent-client-protocol` 5.9.0, with our own child process. All connection types are `Send`, so no `LocalSet` is needed. |
| Codex | Native App Server over stdio. `codex-acp` would add a layer on top of the same server. |
| Claude | `claude-agent-acp` as a child process. It is the official bridge, Apache-2.0. |
| AGY, OpenCode | Their built-in ACP mode. AGY needs version 1.5 or newer. |
| Message bus between agents | Our own SQLite queue. None of the reference projects has one that survives a restart *and* limits loops. |

## Installed programs on the development machine

| Program | Version | Finding |
|---|---|---|
| `codex` | 0.174.0 | App Server handshake and account check work (*verified*, with an empty home directory, so without an account). 0.178.0 is current; the messages used here have the same format in its published schema |
| `opencode` | 1.19.4 | ACP v1 handshake works, offers session resume (*verified* in the same way). Has to be updated to 2, see below |
| `agy` | 1.4.8 | Has no `acp` subcommand. The changelog adds it in 1.5.0, so it has to be updated |
| `claude` | 2.1.337 | The ACP bridge `claude-agent-acp` is a separate package and not installed. 0.118.0 is current, needs Node 22 |

Not tested, because it needs the owner's accounts: real prompts, sign-in, limits, session continuity, cancellation and
permission behaviour of all four. `tests/live.rs` does this on request, see the [runbook](runbook.md).

## Behaviour that shaped the code

Codex App Server (`openai/codex`, `codex-rs/app-server`)

- JSON-RPC without the `jsonrpc` field (*verified*).
- A missing thread is reported with the generic code -32600 and the text "no rollout found for thread id" (*verified*).
  Only that text leads to a new session; other errors are reported, so trouble never discards a session.
- The answer is the `agentMessage` item with `phase: "final_answer"`, otherwise the last one.
- `account/read` tells a ChatGPT plan from an API key. An API key is refused unless `allow_api_key = true`.

ACP

- A pending SDK request may stay open forever when the child exits with status 0. Every wait is therefore raced against
  process exit, a deadline and cancellation.
- `claude-agent-acp` starts a session in `auto` mode (*verified*). The config must name a mode for reading and one for
  writing, and a mode the agent does not offer stops the turn.
- OpenCode allows every tool by default (*verified*), and version 2 ignores `OPENCODE_PERMISSION`, which version 1 used
  (*verified*: 2.5.1 then ran a command without asking). `OPENCODE_CONFIG_CONTENT` works in both, but a project's own
  `opencode.json` wins over it, so `OPENCODE_DISABLE_PROJECT_CONFIG` must be set too. The program checks both.
- OpenCode offers its modes as a session option instead of `modes` (*verified*). In version 2, refusing one request ends
  the whole turn as `cancelled` (*verified*). The `reader` mode forbids edits beforehand, so a discussion is not lost
  because of one.
- Antigravity sends questions to the user as permission requests with ids starting with `interaction_`. Approving one
  would pick an answer, so they are cancelled.
- "Allow always" options are never chosen. They would bypass the owner from then on.

Telegram

- Whether one bot sees messages of another bot is **not proven**; documentation and projects disagree. The design does
  not depend on it.
- `sendMessage` has no idempotency key. A send with an unclear result is recorded as uncertain and not repeated.
- teloxide-core's HTTP client gives up after 17 seconds and ignores the polling timeout (*verified*), so polls are 10
  seconds long.

## Reviewed projects

### Rust bridges

| Project | License | Finding | Decision |
|---|---|---|---|
| [roy](https://github.com/strelov1/roy) | **none** | Good ownership of the child and its death (`crates/roy/src/transport/acp/mod.rs`). Uses only `kill_on_drop`, so grandchildren survive; the idle sweep does not check for running turns (`manager.rs`). Scripted fake agent in its tests | Ideas only |
| [agentbridge](https://github.com/warren830/agentbridge) | MIT | Drops events when a channel is full and holds the child's mutex while waiting for it (`acp/session.rs`). Telegram buttons are shown but their presses are discarded | Skip |
| [openab](https://github.com/openabdev/openab) | MIT | Process groups and an environment allowlist (`connection.rs`), cancellation that does not wait for the session lock (`pool.rs`). Approves all permission requests; counts mention offsets in the wrong unit | Adopt ideas |

### Protocol and runtimes

| Project | License | Finding | Decision |
|---|---|---|---|
| [ACP Rust SDK](https://github.com/agentclientprotocol/rust-sdk) | Apache-2.0 | Official, `Send`, accepts our own pipes | Dependency |
| [claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp) | Apache-2.0 | Offers resume and load. A cancellation may take up to 30 seconds | External program |
| [codex-acp](https://github.com/agentclientprotocol/codex-acp) | Apache-2.0 | Wraps the App Server | Skip, native client instead |
| [acpx](https://github.com/openclaw/acpx) | MIT | Rules for resume, load and new session (`reconnect.ts`), permissions by kind of tool, shutdown in stages, list of agent quirks | Adopt ideas |

### Telegram and collaboration

| Project | License | Finding | Decision |
|---|---|---|---|
| [telegram-ai-bridge](https://github.com/AliceLJY/telegram-ai-bridge) | MIT | The loop limit never counts: `setA2AMetadata` (`bridge.js`) is not called anywhere (*verified*). Approval ids start at 0 again after a restart | Addressing and splitting ideas, not the bus |
| [tg-bridge-channel](https://github.com/AliceLJY/tg-bridge-channel) | MIT | Handles output that arrives after a timeout | Idea only |
| [takopi](https://github.com/banteg/takopi) | MIT | Best outbox (`telegram/outbox.py`) and worktree handling. Repeats `sendMessage` after unclear errors; finds names inside other words | Adopt ideas |
| [repowire](https://github.com/prassanna-ravishankar/repowire) | README says MIT, **no license file** | Durable queue with claims, delegation rules. Approval presses are not tied to a user | Ideas only |
| [acpgram](https://github.com/selesnow/acpgram) | MIT | Knows how to start all four runtimes; does not resend after a timeout. Permissive defaults for administrators | Adopt ideas |
| [llm-council](https://github.com/karpathy/llm-council) | **none** | Independent answers, then anonymous ranking, then one chairman | Idea only, with votes on an exact version instead of a chairman |
| [openclaw](https://github.com/openclaw/openclaw) | MIT | Very large; only polling, approvals and schedules were read. Stores an update before moving the offset, collapses missed runs into one | Adopt ideas |

### Not reviewed

Cloned and pinned, but not read in depth because the questions above were answered: zeroclaw, picoclaw, nanoclaw,
nullclaw, ironclaw, hermes-agent, rayclaw, ccbot, TeleCode, CodexClaw, claudebot, openacp, agent-telegram-bridge,
agent-bridge, acp-connector, Agent2Telegram, antigravity-cli. No statement about their quality is made here.
`agent-telegram-bridge` and `antigravity-cli` have no license file.
