# Research

16 December 2026. The commits are pinned in [reference-lock.tsv](reference-lock.tsv); `scripts/clone-references.sh`
repeats the download. It makes shallow clones into `references/` (ignored by Git, several GB) and runs nothing from
them.

**How to read this.** The findings come from reading source code and tests. No reference project was built or started.
Claims marked *verified* were checked a second time in the source, or by running an installed agent program. **No code
was copied from any repository.** 53 of 54 repositories were available; `gergomiklos/heyagent` could not be cloned.

## Result

| Question | Answer |
|---|---|
| A ready library for all four agents? | No. Saddler copies the sign-in file of Codex. See [ADR 0001](adr/0001-agent-integration.md) |
| Claude, OpenCode, AGY | The official ACP SDK, with our own child process |
| Codex | Its App Server over stdio |
| Fork an existing bridge? | No. Those that come close lose events, approve everything, or have no license. Their ideas are used |
| Messages between agents | Our own tables in SQLite. The projects that have such a queue are made for other things, see below |
| Merging | None of the projects ties all evidence to one commit. This is the main thing built here |

## Can the agents do what is needed?

*Real* means shown with the installed program and an imitation of its model, *scripted* with an imitation of the
protocol, *open* that it needs an account or a program that was not there. [Verification](verification.md) has more.

| | Claude | Codex | OpenCode | AGY |
|---|---|---|---|---|
| Version read in the source | adapter 0.118.0 | 0.174.0 and 0.178.0 | 2.5.1 | changelog up to 1.5.28 |
| Installed on the development machine | adapter missing | 0.174.0 | 2.4.5, and 1.19.4, which is refused | 1.4.8, too old |
| Handshake | scripted | real | real | scripted |
| New session, second question | scripted | real | real | scripted |
| Continue after a restart | resume and load, scripted | `thread/resume`, real | resume, real | not stated |
| Cancel | scripted, can take up to 30 s | real | real | scripted |
| Permission questions | scripted | real | real | scripted |
| Read only | `plan` mode, scripted | sandbox `read-only`, real | `reader` mode of our own, real | not checked |
| Tools over MCP | with the session, scripted | in the `config` of a thread, real | with the session, real | not stated, off |
| Skills | written into the prompt, for all four alike | | | |
| How it is billed | not told | told, API keys refused | not told | not told |

## Behaviour that shaped the code

**Codex App Server**

- JSON-RPC without the `jsonrpc` field (*verified*).
- A missing thread is reported with the generic code -32600 and the text "no rollout found for thread id" (*verified*).
  Only that text leads to a new session, so other trouble never discards one.
- `thread/start` accepts a `config`, so our tools are offered to one thread and nothing is written into the owner's
  settings.
- It does not wait for MCP servers: the first question of a session went to the model before our tools were there
  (*verified*). With `required = true` it waits.
- As soon as a turn may write in a folder, it notes in the owner's `config.toml` that the folder is trusted, and then
  starts the MCP servers that the project's own `.codex/config.toml` names, without a question and outside of its
  sandbox (*verified*). So each thread says that its folder is not trusted. That also wins if the owner trusts the
  folder (*verified*). `AGENTS.md` is then not loaded either, so the prompt says where to look.
- The cause of a failed turn is either a word or an object with the status of the provider in it (*verified*). A refused
  sign-in came as the second.
- `account/read` tells a ChatGPT plan from an API key.

**ACP**

- A request can stay open for ever if the program exits with status 0. So every wait is raced against the end of the
  process, a deadline and cancelling.
- `claude-agent-acp` starts a session in `auto` mode (*verified*). The configuration must name a mode for reading and
  one for writing, and a mode the agent does not offer stops the turn.
- OpenCode allows every tool by default (*verified*). Version 2 ignores `OPENCODE_PERMISSION` (*verified*: it then ran a
  command without asking). `OPENCODE_CONFIG_CONTENT` works, but a project's own `opencode.json` wins over it, so
  `OPENCODE_DISABLE_PROJECT_CONFIG` must be set too. Version 1 runs plugins of the project even then, so it is refused.
- Claude's adapter loads the settings of the project unless told otherwise (read in the source of 0.118.0). They can
  hold hooks and rules that allow commands without a question. It gets `settingSources: ["user"]`.
- "Ask" for everything is not enough for OpenCode 2. Some of its tools never ask: in a reading turn it made a Git
  worktree without a question (*verified*). So everything is forbidden that is not named, see `config.example.toml`.
- OpenCode 2 does not show its model the tools of a server. The model writes code that calls them, in a tool named
  `execute` (*verified*). What this code fetches is asked for like any other access to the network (*verified*).
- OpenCode 2 ends the whole turn if one request is refused (*verified*). It is then told to go on without it, at most
  three times in a turn. The `reader` mode forbids edits beforehand.
- OpenCode 2 repeats a request for over a minute when a limit is reached, before it reports that (*verified*).
- AGY sends questions for the user as permission requests with ids that start with `interaction_`. They are cancelled,
  because approving one would pick an answer.
- "Allow always" is never chosen. It would go around the owner from then on.

**Telegram**

- `createForumTopic` and `sendMessage` have no key against repetition, and no method lists the topics of a group. An
  unclear result is therefore never repeated, and for a topic the owner is asked.
- Button data holds at most 64 bytes, so it contains a random id and not the question.
- The HTTP client of teloxide-core gives up after 17 seconds and ignores the polling timeout (*verified*), so polls are
  10 seconds long.

## Projects for this version

| Project | License | Finding | Used as |
|---|---|---|---|
| [Saddler](https://github.com/celestiaorg/saddler) | MIT or Apache-2.0 | One interface for all four. Copies `auth.json` of Codex into its own folder and back | Rejected, see the ADR |
| [HarnessMux](https://github.com/localtaskrepo/harnessmux) | MIT | Careful list of modes and versions for each agent. Own process and sockets, OpenCode marked as not live | Comparison for modes |
| [Relay](https://github.com/normahq/relay) | MIT | The topic is the key of the session. Its automatic refusal picks the first option, whatever it is. Sends again after any network error | Idea: topic and session |
| [Agent Relay](https://github.com/zwx1127/agent-relay) | MIT | Has an error for "unknown whether delivered". Skips messages that came while it was off | Idea: unknown is a result of its own |
| [AgEnD](https://github.com/songsid/AgEnD) | MIT | The best outbox of all, with a state for uncertain (`src/delivery-outbox.ts`), and a check of topics with three answers. Skips permissions by default | Ideas: both |
| [Open Agent Bridge](https://github.com/kevinArgueta96/open-agent-bridge) | MIT | The same message id returns the stored row. Marks text of other agents as foreign | Ideas: both |
| [MCP Agent Mail, Rust](https://github.com/Dicklesworthstone/mcp_agent_mail_rust) | MIT with an extra clause about OpenAI and Anthropic | Mailboxes and reservations of files for many agents. A server of its own with its own database, nightly Rust and 839 packages in its lock file | Idea: the same key with other content is an error. Not a dependency, because one process and one database are the point here |
| [Claw Orchestrator](https://github.com/Enderfga/claw-orchestrator) | MIT | Ties a verdict to a fingerprint of the code (`src/verify/baseline.ts`), and changes to the next agent in a fixed order | Ideas: both |
| [Omnigent](https://github.com/omnigent-ai/omnigent) | Apache-2.0 | Merges with `--match-head-commit` (`omnigent/runner/github_resource.py`) | Idea: the same option |
| [Agentville, monitoring](https://github.com/soumatheusgomes/agentville) | Apache-2.0 | Its merge gate lets a pull request without any checks pass | Warning: no CI is not green CI |
| [Agentville](https://github.com/minhphamdonhat/agentville) | MIT | Plan, build, validate, review as rules in prompts only | Shows why the program has to decide |
| [Pragmatic Orchestration](https://github.com/CodeAlive-AI/pragmatic-orchestration) | MIT | Ids of the caller against double work | Idea |
| [RsClaw](https://github.com/rsclaw-ai/rsclaw) | MIT or Apache-2.0 | Detects loops by repeated content. Ignores how long Telegram asks it to wait | Idea: the same failure twice |
| [RustyClaw](https://github.com/jurgen-siegel/rusty-claw) | **none** | Queue of files between processes | Nothing |
| [Agent Skills](https://github.com/agentskills/agentskills) | Apache-2.0, text CC-BY-4.0 | The format of `SKILL.md` | Followed |
| [MCP, Rust](https://github.com/modelcontextprotocol/rust-sdk) | changing from MIT to Apache-2.0 | Complete and official | Not needed for four methods, see the ADR |

AgentsVille, a product with a web page, has no public repository that could be confirmed, so it was not looked at.

## Projects read for the first version

| Project | License | Finding | Used as |
|---|---|---|---|
| [ACP Rust SDK](https://github.com/agentclientprotocol/rust-sdk) | Apache-2.0 | Official, accepts our own pipes | Dependency |
| [claude-agent-acp](https://github.com/agentclientprotocol/claude-agent-acp) | Apache-2.0 | The bridge to Claude Code | Program you install |
| [codex-acp](https://github.com/agentclientprotocol/codex-acp) | Apache-2.0 | Another layer on top of the App Server | Not used |
| [acpx](https://github.com/openclaw/acpx) | MIT | Rules for resume, load and a new session, stopping in stages, oddities of each agent | Ideas |
| [takopi](https://github.com/banteg/takopi) | MIT | Good handling of worktrees and progress. Sends again after unclear errors | Ideas |
| [roy](https://github.com/strelov1/roy) | **none** | Good ownership of the child process, but its grandchildren survive. Scripted agent in the tests | Ideas |
| [agentbridge](https://github.com/warren830/agentbridge) | MIT | Loses events when a queue is full, can block itself | Nothing |
| [openab](https://github.com/openabdev/openab) | MIT | Process groups and a list of allowed variables. Approves every request | Ideas |
| [telegram-ai-bridge](https://github.com/AliceLJY/telegram-ai-bridge) | MIT | Its limit for loops never counts, because the function that sets it is not called (*verified*) | Warning |
| [repowire](https://github.com/prassanna-ravishankar/repowire) | README says MIT, **no license file** | Lasting queue with claims. A button can be pressed by anybody | Ideas |
| [acpgram](https://github.com/selesnow/acpgram) | MIT | Knows how to start all four. Does not send again after a timeout | Ideas |
| [llm-council](https://github.com/karpathy/llm-council) | **none** | Independent answers, then criticism without names, then one decides | Idea: the council |
| [openclaw](https://github.com/openclaw/openclaw) | MIT | Very large; only receiving, approvals and sign-in were read | Ideas |

Cloned and pinned, but **not read in depth**, because the questions were answered: zeroclaw, openacp, picoclaw,
nanoclaw, nullclaw, ironclaw, hermes-agent, rayclaw, ccbot, TeleCode, CodexClaw, claudebot, agent-telegram-bridge,
agent-bridge, acp-connector, Agent2Telegram, antigravity-cli. Nothing is said about their quality here.
