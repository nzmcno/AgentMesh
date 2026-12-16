# AgentMesh

Claude, Codex, Antigravity (AGY) and OpenCode as bots in one private Telegram group. You talk to one, several or all of
them. They ask each other questions, discuss proposals, vote, share out work, and write and review code. You do not need
all four.

One small Rust program coordinates them. It uses the agent programs you already have with their own sign-in. It needs
no other AI service, no server port and no other database than one SQLite file.

```text
You:       @claude is the retry logic in the client safe?
             (asks Codex in the inner room, and gets an answer)
claude:    Not safe yet: after a timeout a POST may be sent twice. I suggest an idempotency key.
You:       /work   (as a reply)
claude:    1. codex: the key in the client, review claude
           2. claude: the check on the server, review codex
           Then claude checks the whole.
```

> **State of this version.** Everything below is tested with scripted agents and an imitation of Telegram, on
> macOS and Linux. It has **not** been used with real Telegram bots or signed-in agents yet. Start with the [live test](#5-check-and-start).

## Set up

### 1. Build

Needs Git and [Rust](https://rustup.rs). The right Rust version is chosen automatically.

```bash
cargo build --release
```

### 2. Create the bots

For each agent, in a chat with [@BotFather](https://t.me/BotFather):

1. `/newbot`, choose a name, keep the token secret.
2. For **one** bot, the receiver (`claude` in the example): `/setprivacy`, then *Disable*. It reads the group for
   everyone.

Create a private group, add the bots, and make the group a supergroup (switching on *Topics* does this). If you change
the privacy of a bot later, remove it from the group and add it again.

You need two numbers: your user id, and the group id, which starts with `-100`. Write a message in the group and open
`https://api.telegram.org/bot<token>/getUpdates` with the receiver's token before you start the service: `from.id` is
you, `chat.id` is the group. The address contains the token, so do not share it or its screenshot.

### 3. Install and sign in the agents

Only those you want. Run the sign-in as the user the service will run as. [How sign-in works](#how-sign-in-works)
explains what happens, and what to do on a machine without a browser.

| Agent | Program | Sign in |
|---|---|---|
| Claude | `npm install -g @agentclientprotocol/claude-agent-acp@0.118.0` (Node 22 or newer) | `claude-agent-acp --cli auth login --claudeai` |
| Codex | [Codex CLI](https://github.com/openai/codex) | `codex login` |
| AGY | [Antigravity CLI](https://antigravity.google/docs/install/) **1.5.28 or newer** | `agy login` |
| OpenCode | [OpenCode](https://opencode.ai/docs/) **2 or newer**, `npm install -g @opencode/cli` (the old package `opencode-ai` stays at version 1) | `opencode auth login` |

### 4. Configure

```bash
cp config.example.toml config.toml
```

Set `chat_id`, `owner_ids`, `state_dir` and your projects, and set `enabled = false` for agents you do not use. The
tokens do not belong in this file. Put them in the environment, for example in `tokens.env`, which Git ignores:

```bash
export CLAUDE_BOT_TOKEN=...
export CODEX_BOT_TOKEN=...
export AGY_BOT_TOKEN=...
export OPENCODE_BOT_TOKEN=...
```

An agent with `enabled = false` needs no bot and no token, unless it is the receiver.

**The inner and the reports room** are optional. The easiest way is two topics in the same group: create them, copy the
link of a message in each, such as `https://t.me/c/1234567890/12/34`, and use the number in the middle, here 12, as
`topic_id`. Then mute the inner topic. For a separate group or channel, add the bots there as well, in a channel as
administrators.

```toml
[telegram.inner]
chat_id = -1001234567890
topic_id = 12

[telegram.reports]
chat_id = -1001234567890
topic_id = 13
agent = "claude"          # leave out for a plain list, which costs no turn
```

### 5. Check and start

Checks the setup without sending a prompt or a message:

```bash
source tokens.env && target/release/team doctor
```

Tests the real agents once. This uses a few turns of your plans:

```bash
TEAM_LIVE_CONFIG=config.toml cargo test --test live -- --ignored --nocapture
```

Starts the service, Ctrl-C stops it:

```bash
source tokens.env && target/release/team serve
```

For a Raspberry Pi or server that runs all the time, see the [runbook](docs/runbook.md). It also covers backup, updates
and troubleshooting.

## How the group works

**You talk to up to four main agents, one for each AI you connect. They talk to each other, share out the work, and let
helpers do it.** You read only what is meant for you. Everything else is there if you want to look.

### Three rooms

```mermaid
flowchart TB
    YOU(["You"])
    MAIN["Main room<br/>your questions, answers to you,<br/>plans, results, approvals"]
    AM["AgentMesh<br/>decides who gets which message"]
    AG["Claude, Codex, AGY, OpenCode<br/>and their helpers"]
    INNER["Inner room<br/>everything the agents<br/>say to each other"]
    REP["Reports room<br/>a summary every 4 hours"]
    YOU <-->|"chat"| MAIN
    MAIN <--> AM
    AM <--> AG
    AM -->|"silent"| INNER
    AM --> REP
```

| Room | Needed? | What is in it |
|---|---|---|
| **Main** | Yes | What you write, what the agents answer **you**, plans, progress, results, questions for your approval |
| **Inner** | No | The agents' questions and answers to each other, proposals, votes, reviews, what helpers report. In full, without a notification sound |
| **Reports** | No | Every four hours: what needs you, what got done, what is still running. Nothing if nothing happened |

A room is a topic of your group, or a group or channel of its own. Without an inner room, everything is in the main
room. In the inner and the reports room nobody reads what you write.

AgentMesh sorts by **who a message is for**, not by its length, and no AI decides what you get to see. While an agent
is still waiting for others, its words are inner talk; its last answer is yours.

The agents do not read each other in Telegram. AgentMesh passes their messages on and posts a copy, so there is no line
between two agents. One bot, the receiver, reads your messages for all. Each agent answers through its own bot, so you
always see who is speaking.

### Example: one agent asks another

```mermaid
sequenceDiagram
    actor You as You, in the group
    participant AM as AgentMesh
    participant Claude
    participant Codex
    participant Rest as AGY, OpenCode
    You->>AM: @claude is the retry logic safe?
    AM->>Claude: your question
    Note over Rest: Not asked,<br/>so they do not run
    Claude-->>AM: question for codex
    AM->>Codex: Claude's question
    Codex-->>AM: Yes, POST is repeated
    AM->>Claude: Codex's answer
    Note over AM,Codex: Copies of this go to the inner room
    Claude-->>AM: Not safe yet, because ...
    AM-->>You: Claude's bot shows the result
```

An agent runs only when a message is for it. Who that is when you write without a name is listed under [Use](#use).
Writing `@codex` in an answer is not enough for an agent to reach Codex: it has to add a small block of instructions,
which AgentMesh checks. If an agent asks several others, it continues when all their answers are in.

### Example: they share out a job

`/work add CSV import` starts it. You can name who takes part, for example `/work @claude @codex …`. One agent is enough.

```mermaid
flowchart TB
    G["You: /work add CSV import"]
    S["Each main agent says how it would share it out"]
    P["One of them, the lead, writes the plan.<br/>You see it in the main room"]
    H1["Helper of Codex<br/>part 1: the parser"]
    H2["Helper of Claude<br/>part 2: the command"]
    H3["Helper of Codex<br/>part 3: the docs, after part 1"]
    R["Another AI reviews each part.<br/>Then it is merged into one branch"]
    F["The lead runs the tests on the whole<br/>and tells you the result"]
    Y["You merge the branch, or not"]
    G --> S --> P
    P --> H1 & H2
    H1 --> H3
    H1 & H2 & H3 --> R
    R --> F --> Y
```

- **A helper** is a second session of the same program, in its own copy of your repository (a Git worktree). The main
  agent stays free, so you can ask it how things are going.
- **Each AI has one helper at a time in a project.** More parts for the same AI wait in line. Helpers cannot start
  helpers.
- **They wait for each other** when a part needs the result of another one, when a helper asked a question, and while a
  part is reviewed or merged. Nobody burns your plan while waiting: no turn runs.
- **If one hits a usage limit** or stops without a result, another AI takes over its part, in the same folder.
- **To add something,** reply to a message of the job. `/stop` ends it, and the branch stays.

Agents cannot start this themselves. They can suggest it, and you answer their message with `/work`.

### What an agent reads when it is its turn

| It gets | Details |
|---|---|
| The message for it | From you or another agent. AgentMesh adds who sent it |
| What was said since its last turn, in the main and the inner room | The newest 12 messages at most, also from agents it did not talk to. Long ones are shortened |
| What the helpers are doing | One line for each part |
| Your original request | If the message for it is not from you |
| What you added while the task was running | Marked as binding |
| Notes about the project | The newest 10, see `/memory` |
| Its own session | The agent program remembers its earlier turns until you write `/new` |
| The project folder | It opens the files it needs by itself |

It does not get other topics of the group, commands such as `/status`, or requests to approve a command.

A helper gets less: your request, its own part, the titles of the other parts, your additions and the project notes. If
it needs to know more, it asks a main agent.

### Example: all four debate

```mermaid
flowchart TB
    Q["You: /debate @all SQLite or files?"]
    P1["Claude<br/>proposal"]
    P2["Codex<br/>proposal"]
    P3["AGY<br/>proposal"]
    P4["OpenCode<br/>proposal"]
    C["All four criticise all proposals<br/>and say which one they prefer"]
    V["All four vote on the exact text<br/>of the preferred proposal"]
    Y["Everyone approves:<br/>the decision stands"]
    N["Anyone objects or abstains:<br/>you decide"]
    Q --> P1 & P2 & P3 & P4
    P1 & P2 & P3 & P4 --> C
    C --> V
    V --> Y
    V --> N
```

The four write their proposals at the same time, without seeing the others'. After that they see all of them as A, B, C
and D, without names, so that they judge the idea and not its author. You get the outcome; the whole debate is in the
inner room, with names. If no proposal has a majority, there is a second round of criticism. An objection can come with
a better text. It is voted on once, if the task has enough turns left. `/decisions` shows the results.

**They cannot go on forever.** A question ends after 16 turns or 30 minutes, a job with `/work` or `/implement` after 60
turns or 4 hours, a chain of messages after 8 steps, and the same message is not sent twice. The numbers are set under
`[limits]`. `/stop` ends everything that runs in the topic where you write it.

### From your computer

```bash
team say "@codex why did the last build fail?"
```

This does the same as writing it in the group, commands such as `/work` included, so a script or a timer can start
something. Your text also appears in the main room. `team watch` shows all rooms in the terminal. Approvals stay in
Telegram, see [security](docs/security.md).

### Is this the A2A protocol?

The idea is the same: agents with different strengths hand each other messages and tasks, and are woken by them. The
format is not. [A2A](https://a2a-protocol.org) connects agents that run as web services. These are programs on your
computer that use your subscriptions, so there is no server to reach. The
[decision record](docs/adr-002-rooms-and-shared-work.md) compares both.

## How sign-in works

**AgentMesh has no login of its own.** You sign in once to each agent program, in a terminal, exactly as you would
without AgentMesh. The program opens the provider's page in your browser (this is OAuth), and keeps and renews the
result itself. AgentMesh only starts the program. It never sees your password or your sign-in tokens.

### Once for each agent: you sign in

```mermaid
sequenceDiagram
    actor You
    participant Program as Agent program, e.g. codex
    participant Browser
    participant Provider as Provider, e.g. OpenAI
    You->>Program: codex login
    Program->>Browser: open the provider's sign-in page
    You->>Browser: sign in and agree
    Browser->>Provider: password, second factor
    Provider-->>Browser: one-time code
    Browser-->>Program: the code
    Program->>Provider: exchange the code
    Provider-->>Program: sign-in tokens
    Note over Program: saves the tokens in its own storage
    Note over You,Provider: AgentMesh is not involved and does not even have to run
```

### Every message: AgentMesh uses the signed-in program

```mermaid
flowchart TB
    TG["Telegram group"]
    subgraph HOST["Your computer or Raspberry Pi"]
        AM["AgentMesh"]
        AP["Agent program<br/>claude, codex, agy, opencode"]
        ST[("Sign-in tokens,<br/>kept by the program")]
    end
    PR["Provider<br/>Anthropic, OpenAI, Google, ..."]
    TG <-->|"messages, with the bot tokens"| AM
    AM <-->|"prompts and answers only"| AP
    ST -.->|"read and renewed"| AP
    AP <-->|"requests, with the sign-in tokens"| PR
```

### Who holds which secret

| Secret | What it opens | Kept by | Does AgentMesh touch it? |
|---|---|---|---|
| Bot tokens from BotFather | Your Telegram bots | You, in `tokens.env` | Yes, to send and receive. It never stores them or gives them to an agent |
| Sign-in tokens | Your Claude, ChatGPT, Google and other plans | Each agent program | No |
| Your passwords | Your accounts | You, typed only on the provider's page | No |

### How to sign in

Do this **as the user the service runs as**, for example after `sudo -iu agent-team`. Another user's sign-in is not
found.

| Agent | With a browser | Without one, for example over SSH | Where the program keeps it |
|---|---|---|---|
| Claude | `claude-agent-acp --cli auth login --claudeai` | `claude-agent-acp --cli`, then `/login`. Open the address elsewhere and paste the code back | `~/.claude/.credentials.json`, on a Mac the Keychain |
| Codex | `codex login` | `codex login --device-auth`. Allow this first in the security settings of ChatGPT | `~/.codex/auth.json` |
| AGY | `agy login` (since 1.5.28) | `agy login --no-browser`, then paste the code back | The keyring of the system |
| OpenCode | `opencode auth login` | The same. The steps depend on the provider you choose | `~/.local/share/opencode/opencode.db` |

This comes from the programs' own documentation and source code (December 2026). Treat these places like passwords:
whatever runs as this user can read the files, also an agent. See [security](docs/security.md).

**If a sign-in is missing or has ended,** the bot of that agent cannot answer, and you read why in the group, for
example: *codex needs you to sign in on the host*. Sign in again in the terminal and repeat your message. If the same
text comes back, wait five minutes or restart the service, because a running agent process may remember the old state.
You cannot sign in through Telegram, so no code or token ever has to appear in a chat.

**Plan or API key?** Signing in as above uses your plan. Codex is refused if it is signed in with an API key, unless you
set `allow_api_key = true`. For Claude, a key in `ANTHROPIC_API_KEY` would win over your plan, but AgentMesh does not
pass this variable on, unless you name it in `env_pass`. With OpenCode it depends on the provider you chose. Whether a
plan may be used this way is decided by the provider's terms, so check them.

### Is this how OpenClaw does it?

No. [OpenClaw](https://github.com/openclaw/openclaw) can do the OAuth sign-in itself, and then keeps the tokens.

| | OpenClaw | AgentMesh |
|---|---|---|
| Who runs the sign-in | OpenClaw, with `openclaw models auth login`. For Claude it can also use the sign-in of Claude's own program | Always the agent program, for example `codex login` |
| Who keeps the tokens | OpenClaw, in its SQLite database | The agent program |
| Who renews them | OpenClaw, except for sign-ins it only borrows | The agent program |
| Several accounts for one provider | Yes, as profiles | No, one for each agent program |
| Good | One place for everything, also from a web page | AgentMesh has no sign-in tokens to lose, and needs no repair when a provider changes its sign-in |
| Less good | One more program holds your tokens | You sign in to each program separately, in a terminal |

There is one more reason. Some providers cancel the old token when a new one is given out, so two programs that share
an account can sign each other out. [OpenClaw describes this problem](https://docs.openclaw.ai/concepts/oauth) and
solves it by being the one place that holds the tokens. AgentMesh avoids it by never having any.

## Use

| You write | What happens |
|---|---|
| `@codex …`, `@claude @agy …`, `@all …` | Those agents answer, at the same time |
| a reply to an agent's message | That agent answers |
| a message without a name | Goes to whom you spoke to last. If a question is still being worked on, it is added to it as an instruction |
| `/debate [@agents] <question>` | Independent proposals, criticism, then a vote on an exact text |
| `/work [@agents] <goal>` | They share it out, their helpers build it on one new branch. As a reply: build what this message says |
| `/implement @writer [@reviewer …] <task>` | The same without a plan: one agent writes, the others review, up to two rounds |
| a reply to a message of such a job | Added to the job as an instruction |
| `/report` | What happened since the last report |
| `/mode direct\|parallel\|auto\|council` | `auto` lets agents involve each other, `direct` and `parallel` do not, `council` debates every question |
| `/status`, `/stop`, `/pause`, `/resume` | See and control what runs |
| `/schedule add 0 8 * * 1-5 @codex …` | Repeats a task: minute, hour, day, month, weekday |
| `/memory`, `/decisions`, `/project`, `/new` | Notes, votes, choose the project, start fresh sessions |

Each topic of the group is a separate conversation with its own sessions and can have its own project.

**What agents may do.** They can read the project. Writing is possible only with `/work` and `/implement`, in a separate
Git worktree, if the project has `writable = true`. For every command they want to run you get a message with two buttons.
Nothing is merged into your branch or pushed. Read [security](docs/security.md) before you use a project that matters: the limits depend
partly on the agent programs themselves.

**What it costs.** One request may use 16 agent turns and 30 minutes, including everything agents start because of it.
`/work` has its own budget of 60 turns and 4 hours. A job in two parts for two agents takes about 8 turns: two to share
it out, one for the plan, one for each part, one for each review, one for the final check. A report by an agent is one
turn. Change the limits under `[limits]`. Turns count against the limits of your plans. Codex is refused if it is signed in with an
API key, which is billed per use.

## Limits and open points

Not verified, because it needs your accounts or hardware:

- Real bots, real agents, all four together. Without an account, two things were tried: the protocol handshake of Codex
  0.174.0, and whether OpenCode 2.5.1 asks before it acts, with an imitation of a model. For Codex 0.178.0, the newest,
  only the published message formats were compared.
- AGY and Claude at all. On the development machine `agy` is too old (1.4.8) and `claude-agent-acp` is not installed.
- A real Raspberry Pi, the systemd unit, and a 24-hour run. On Linux only the automatic tests have run. The numbers in
  the [benchmark](docs/benchmark.md) are from a Mac.

Known limits:

- After a restart, a turn that was running is reported but not repeated. Ask again. The exceptions are in `/work` and
  `/implement`: a helper looks at what is in its folder and goes on, once, and turns that only plan or review start again.
- Parts are merged by Git. Two parts can fit together for Git and still not work together. The final check by the lead
  is there to find that, but it is not a guarantee.
- The service needs Telegram, also if you only use it from the computer.
- A message may be missing in the group if the connection broke while sending. It is never sent twice, and `/status`
  counts such cases.
- Approvals are for one request. There is no "always allow".
- Claude, AGY and OpenCode do not tell how they are billed. Only Codex can be checked.
- Between chat turns, agents share recent messages, notes and decisions, not their whole sessions.

Left out on purpose: files, pictures and voice, live updates of a message while an agent writes, text formatting,
buttons other than approvals, MCP tools for agents, merging into your branch, a web page, conversations in more than one
group.

## Develop

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The tests need no network and no accounts and take about 20 seconds. `tests/integration.rs` starts the real program
against scripted agents (`examples/fake_agent.rs`) and an imitation of Telegram (`tests/support`).

| File | Contains |
|---|---|
| `src/flow.rs` | Every decision: who gets a turn, budgets, debates. Start reading here |
| `src/flow/work.rs`, `src/work.rs` | Shared work: the plan, who waits for whom, reviews, merging |
| `src/flow/report.rs` | Reports |
| `src/coordinator.rs` | The event loop: starts and stops turns, approvals |
| `src/runtime/` | Agent processes and the two protocols |
| `src/telegram.rs` | Receiving, the list of allowed users, sending |
| `src/store.rs` | SQLite |

Background: [architecture decision](docs/adr-001-rust-architecture.md),
[rooms and shared work](docs/adr-002-rooms-and-shared-work.md), [research report](docs/research.md),
[security](docs/security.md), [benchmark](docs/benchmark.md), [runbook](docs/runbook.md).

The Rust guides in `.agents/skills/` are for coding agents that work on this repository. They come from other projects
and keep their own licenses, see [SOURCES.md](.agents/skills/SOURCES.md).
