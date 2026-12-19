# ClawMesh

Give Claude Code, Codex, OpenCode and Antigravity (AGY) work from one private Telegram group. Every job gets a topic of
its own. One agent leads it, others review and write, and you approve the plan, the push and the merge with a button.
You do not need all four.

One small Rust program runs on your computer or Raspberry Pi. It uses the agent programs you already have, with their
own sign-in. It needs no other AI service, no open port and no other database than one SQLite file.

```text
General     You:  Fix the double payments after a timeout
            Bot:  Created J-00012 | Fix the double payments after a timeout

J-00012     [Claude • Lead]           Plan: send an idempotency key with every retry …
            [Codex • Plan reviewer]   Approved. One note: the key has to survive a restart
            Bot:  Approve plan:v1?              [Approve plan] [Request changes] [Cancel]
            …
            Bot:  Merge pull request 41?        [Approve merge] [Request changes] [Leave the PR open]
```

> **State of this version.** It is tested with scripted agents and imitations of Telegram and GitHub, also by killing it
> at random moments. It has **not** been used with a real Telegram group, signed-in agents or a real GitHub repository
> yet, so it is not ready for a project that matters. The [list of what is not verified](#what-is-not-verified) is
> below.

The repository is called AgentMesh, the program `clawmesh`.

## How it works

```mermaid
flowchart TB
    YOU(["You"])
    subgraph TG["Private Telegram group with topics"]
        GEN["General<br/>new jobs, overview"]
        J1["Topic of job 12"]
        J2["Topic of job 13"]
    end
    subgraph HOST["Your computer or Raspberry Pi"]
        CM["clawmesh<br/>state, approvals, limits"]
        DB[("SQLite")]
        AG["Claude, Codex,<br/>OpenCode, AGY"]
        WT["A folder and a branch<br/>for each job"]
    end
    GH["GitHub<br/>pull request, CI"]
    YOU --> GEN
    YOU <--> J1
    YOU <--> J2
    GEN --> CM
    J1 <--> CM
    J2 <--> CM
    CM <--> DB
    CM <-->|"turns and tools"| AG
    AG --> WT
    CM -->|"only with your approval"| GH
```

**The agents propose, the program decides.** Which step comes next, whether tests passed, whether a review still counts
and whether something may be pushed or merged is never taken from what a model says. An agent cannot approve anything,
not even by writing that you did.

### The way of a job

```mermaid
flowchart TB
    N["You write in General"] --> P["The lead makes a plan"]
    P --> R["Another agent reviews it"]
    R -->|"has objections"| P
    R --> A{"You approve<br/>the plan"}
    A --> I["One agent writes the code<br/>in the folder of the job"]
    I --> C["Another agent reviews<br/>exactly this commit"]
    C -->|"blocker or major"| F["Repair"]
    C --> T["clawmesh runs your checks"]
    T -->|"red"| F
    F --> C
    T --> PA{"You approve<br/>the push"}
    PA --> PR["Branch and pull request"]
    PR --> CI["CI and reviews on GitHub"]
    CI -->|"red"| F
    CI --> MA{"You approve the merge<br/>of exactly this commit"}
    MA --> M["Merged, and looked up<br/>whether it really is"]
```

- **Every change makes the older evidence worthless.** A review, a test result and an approval belong to one commit.
  After a repair all of them are needed again.
- **It ends somewhere.** After three rounds of planning, three repairs or 60 agent turns a job stops and asks you. The
  same failure twice in a row also stops it.
- **It starts from what is on GitHub now.** A new job gets the newest commit of `base_branch` from there, not the one on
  your computer. Your own branches do not move. Only a `local_only` project starts from your local branch.
- **How far it goes is set for each project** with `completion`: `local_only` ends with a tested commit on a branch,
  `pr_only` with a pull request, `manual_merge` with a merge.

| Mode | What is different |
|---|---|
| `full` | As shown. The default |
| `quick` | Nobody reviews the plan. You still approve it, unless the project has `quick_skips_plan_approval = true` |
| `council` | Several agents plan without seeing each other and criticise the plans without names. The lead decides, and writes down what it did not follow |
| `research` | Ends with a reviewed report. Nothing is changed |
| `supervised` | Like `full`, and after the checks an independent quality auditor compares the commit with every acceptance criterion of the plan and with what the checks really recorded. Nothing is pushed and the job does not end before that audit has passed |

### Who does what

**The lead** is the first agent of `lead_priority` that can work: Claude, then Codex, OpenCode, AGY. If it reaches a
usage limit, is not signed in or keeps crashing, the next one takes over in the same topic, with the plan, the reviews
and the last messages. It does not change back during the job. `/lead codex` changes it by hand.

**One bot speaks for all,** with a label such as `[Codex • Code reviewer]`. An agent runs only when something is for it,
and only one agent at a time writes in a job.

**A review by the author's own agent does not count as independent.** If nobody else can do it, you are asked whether
that is enough.

**In a supervised job the auditor** is the first agent of `auditor_priority` (else `reviewer_priority`) that neither
wrote nor reviewed the commit. It works in a session of its own, reads the change, the plan with its numbered criteria
(`AC-1`, `AC-2`, …), the review and the output of the checks, and hands in a status for every criterion. A gap, a run
that is missing or a major finding is repaired like a finding of the review, within the same three rounds, and the new
commit is reviewed, checked and audited again. You cannot accept a blocking audit; you can accept one only if nobody but
an author of the commit could do it. What only a person or a real environment can show is listed as not verified, in the
question about the push, in the pull request and in the final report. Nothing is called ready for production.

Every blocking finding of a code review or an audit gets an id such as `F-2`, and keeps it when it is reported again.
Each audit has to say for every open one whether it is fixed, with evidence, or still open, and the next code reviewer
is shown the open ones. Only an agent that did not write the commit can close one.

A check counts only if it ran the command that is configured now; after you change one, open jobs run it again. If a
commit changes a script that a check runs, what defines `make`, `npm`, `cargo` or `pytest`, or anything in `.github/`,
reviewers, the auditor and you are told.

### How the agents talk to each other

```mermaid
sequenceDiagram
    actor You
    participant CM as clawmesh
    participant Claude as Claude, the lead
    participant Codex
    You->>CM: in the topic: is the retry safe?
    CM->>Claude: your message
    Claude->>CM: delegate_task to Codex, read only
    CM-->>Claude: it is T-7
    Note over Claude: ends its turn,<br/>waiting costs nothing
    CM->>Codex: T-7 with what it needs
    Codex->>CM: report_result
    CM->>Claude: the result of T-7
    Claude-->>You: No, because …
```

They do not read each other in Telegram. They have ten tools, among them `delegate_task`, `send_message`,
`report_result` and `request_approval`, offered over MCP. An agent without MCP writes the same in a block at the end of
its reply. Every call belongs to the job it comes from, so no agent can reach another job.

There are limits: 12 extra tasks in a job, two levels deep, and one more writer only when the one before is finished.
What the agents write to each other stays out of the topic. If you want to read it, give it a topic of its own with
`audit_thread_id`. Another one, `status_thread_id`, gets a list of all open jobs every four hours.

**Is this the A2A protocol?** The idea is the same: agents hand each other tasks and are woken by the results.
[A2A](https://a2a-protocol.org) connects agents that run as web services, though. These are programs on your computer
that use your own plans, so there is no server to reach.

## Set up

### 1. Install the program

For macOS and Linux, on ARM or x86-64. On a Raspberry Pi use a 64-bit system, on Windows use WSL. Git has to be there.

```bash
curl -fsSL https://github.com/nzmcno/AgentMesh/releases/latest/download/install.sh | sh
```

The [script](scripts/install.sh) downloads the newest version, compares its checksum and puts `clawmesh` into
`~/.local/bin`. It changes nothing else and starts nothing. The same command updates it. `CLAWMESH_VERSION=0.2.0` in
front of `sh` chooses a version, `CLAWMESH_INSTALL_DIR` another folder.

**By hand:** take the file for your computer from the [releases](https://github.com/nzmcno/AgentMesh/releases). If you
have the GitHub CLI, `gh attestation verify <file> --repo nzmcno/AgentMesh` shows that it was built from this
repository. The programs are not signed for macOS, so a file that you downloaded with a browser is blocked until you run
`xattr -d com.apple.quarantine clawmesh`.

**From the source:** with [Rust](https://rustup.rs), `cargo install --locked --git https://github.com/nzmcno/AgentMesh`.

### 2. Create the bot and the group

1. In a chat with [@BotFather](https://t.me/BotFather): `/newbot`, choose a name, keep the token secret.
2. Create a **private** group, turn on *Topics* in its settings, and add only people who may see your code.
3. Add the bot as an administrator with the right to **manage topics**. It needs no other right.

You need two numbers: your user id, and the group id, which starts with `-100`. Write a message in the group and open
`https://api.telegram.org/bot<token>/getUpdates` before you start the service: `from.id` is you, `chat.id` is the group.
The address contains the token, so do not share it or a screenshot of it.

### 3. Install and sign in the agents

Only those you want. Sign in as the user the service will run as. [How sign-in works](#how-sign-in-works) explains what
happens, and what to do on a machine without a browser.

| Agent | Program | Sign in |
|---|---|---|
| Claude | `npm install -g @agentclientprotocol/claude-agent-acp@0.118.0` (Node 22 or newer) | `claude-agent-acp --cli auth login --claudeai` |
| Codex | [Codex CLI](https://github.com/openai/codex) | `codex login` |
| OpenCode | [OpenCode](https://opencode.ai/docs/) **2 or newer**, `npm install -g @opencode/cli` (the old package `opencode-ai` stays at version 1) | `opencode auth login` |
| AGY | [Antigravity CLI](https://antigravity.google/docs/install/) **1.5.28 or newer** | `agy login` |

For pull requests you also need the [GitHub CLI](https://cli.github.com) and `gh auth login`, or a token in `GH_TOKEN`.
Git pushes with the same sign-in if it has none of its own.

### 4. Configure

```bash
clawmesh config example > config.toml
```

Set `allowed_chat_ids`, `owner_user_ids` and your projects, and `enabled = false` for agents you do not use. The file
explains every setting. The token does not belong in it. Put it in the environment, for example in `tokens.env`:

```bash
touch tokens.env && chmod 600 tokens.env
```

```bash
export CLAWMESH_BOT_TOKEN=...
```

**Checks run code that agents wrote.** Either put a sandbox in front of them with `check_sandbox`, or say
`allow_unsandboxed_checks = true` if they may run with the rights of the service. Without one of the two the program
does not start.

### 5. Check and start

Checks the file, the projects, the programs and the protocol handshake. It sends no prompt and no message:

```bash
source tokens.env && clawmesh doctor
```

With `--online` it also asks Telegram, GitHub and Codex whether they accept the sign-in, and Git whether it could push.

Starts the service, Ctrl-C stops it:

```bash
source tokens.env && clawmesh run
```

All commands read `config.toml` in the current folder, or the file after `--config`.

Begin with a test repository and `completion = "local_only"`. For a machine that runs all the time, see the
[runbook](docs/runbook.md). It also covers backup, updates and troubleshooting.

## Use

**In General,** a message is a new job. If you have several projects, the bot asks which one.

**In the topic of a job,** a message goes to the lead. `@codex …`, or a reply to something Codex wrote, goes to Codex.
Ask, correct or add something at any time.

| In General | |
|---|---|
| `/new [project] <task>` | A new job. With `--quick`, `--council`, `--research` or `--supervised` in front you choose the mode |
| `/projects`, `/project <name>` | List them, or choose the one for new jobs |
| `/jobs`, `/status J-5` | Where everything stands |
| `/agents` | Which agents can work, and why not |
| `/skills`, `/skill <name>` | Instructions for agents |
| `/bind J-5` | Written in a topic: make it the topic of that job |

| In a topic | |
|---|---|
| `/status`, `/plan`, `/diff`, `/tests`, `/review`, `/audit`, `/findings` | What there is so far. `/findings` lists every blocking finding of a code review or an audit of a supervised job, by its id |
| `/approve <code>`, `/reject <code> [why]` | Instead of the buttons. The code is in the question |
| `/pause`, `/resume`, `/cancel`, `/retry` | `/cancel` ends the agent and everything it started. The folder stays |
| `/lead <agent>`, `/mode <mode>` | Another lead, or another mode before anything is changed |
| `/ask <agent> <question>` | The same as `@agent` |
| `/skill <name>` | Let the lead use a skill |
| `/close` | Close the topic of a finished job |

Commands for a job also work in General with its number, such as `/cancel J-5`. If you write in the topic of a finished
job, the bot asks whether to open it again.

### From your computer

```bash
clawmesh say "Fix the flaky login test"
```

This is the same as writing it in General, so a script or a timer can start a job. `say --job J-5` writes in a topic,
`status` shows all jobs, and `watch` follows everything that is posted. **Questions are answered only in Telegram:** the
agents run under the same user account as this command, so an agent could approve its own work.

### Skills

A skill is a Markdown file with instructions for one kind of work, in the open [Agent
Skills](https://agentskills.io/specification) format. Nine are built in: `plan`, `plan-review`, `implement`,
`code-review`, `test`, `fix`, `pr-prepare`, `merge-check` and `research`. The fitting one is added to each turn.

Yours go into `~/.config/clawmesh/skills/<name>/SKILL.md`, those of a project into `.agents/skills/` or
`.clawmesh/skills/`. **A skill of a project counts only after you have approved exactly that version,** and its scripts
are never run. A skill is only text: it cannot give a permission or skip a step.

## How sign-in works

**ClawMesh has no login of its own.** You sign in once to each agent program, in a terminal, exactly as you would
without ClawMesh. The program opens the provider's page in your browser (this is OAuth), and keeps and renews the result
itself. ClawMesh only starts the program. It never sees your password or your sign-in tokens.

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
    Note over You,Provider: ClawMesh is not involved and does not even have to run
```

### Every turn: ClawMesh uses the signed-in program

```mermaid
flowchart TB
    TG["Telegram group"]
    subgraph HOST["Your computer or Raspberry Pi"]
        AM["clawmesh"]
        AP["Agent program<br/>claude, codex, opencode, agy"]
        ST[("Sign-in tokens,<br/>kept by the program")]
    end
    PR["Provider<br/>Anthropic, OpenAI, Google, ..."]
    TG <-->|"messages, with the bot token"| AM
    AM <-->|"prompts, answers, tool calls"| AP
    ST -.->|"read and renewed"| AP
    AP <-->|"requests, with the sign-in tokens"| PR
```

### Who holds which secret

| Secret | What it opens | Kept by | Does ClawMesh touch it? |
|---|---|---|---|
| Bot token from BotFather | Your Telegram bot | You, in `tokens.env` | Yes, to send and receive. It never stores it or gives it to an agent |
| Sign-in tokens | Your Claude, ChatGPT, Google and other plans | Each agent program | No |
| Sign-in of GitHub | Your repositories | `gh`, or you in `GH_TOKEN` | It starts `gh` and `git push`, which use it. The variable is not passed to agents or checks |
| Your passwords | Your accounts | You, typed only on the provider's page | No |

### How to sign in

Do this **as the user the service runs as**, for example after `sudo -iu clawmesh`. Another user's sign-in is not found.

| Agent | With a browser | Without one, for example over SSH | Where the program keeps it |
|---|---|---|---|
| Claude | `claude-agent-acp --cli auth login --claudeai` | `claude-agent-acp --cli`, then `/login`. Open the address elsewhere and paste the code back | `~/.claude/.credentials.json`, on a Mac the Keychain |
| Codex | `codex login` | `codex login --device-auth`. Allow this first in the security settings of ChatGPT | `~/.codex/auth.json` |
| OpenCode | `opencode auth login` | The same. The steps depend on the provider you choose | `~/.local/share/opencode/opencode.db` |
| AGY | `agy login` (since 1.5.28) | `agy login --no-browser`, then paste the code back | The keyring of the system |

This comes from the programs' own documentation and source code (December 2026). Treat these places like passwords:
whatever runs as this user can read the files, also an agent. See [security](docs/security.md).

**If a sign-in is missing or has ended,** another agent takes over, and the topic shows which one needs you and the
command for it. Sign in again in the terminal. The agent is tried again after 15 minutes at the latest, or at once if
you write `/retry` in a job that has stopped. You cannot sign in through Telegram, so no code or token ever has to
appear in a chat.

**Plan or API key?** Signing in as above uses your plan. Codex is refused if it is signed in with an API key, unless you
set `allow_api_key = true`. For Claude, a key in `ANTHROPIC_API_KEY` would win over your plan, but ClawMesh does not
pass this variable on, unless you name it in `env_pass`. With OpenCode it depends on the provider you chose.

**Whether a plan may be used this way is decided by the provider, so check the terms.** Anthropic's [legal
page](https://code.claude.com/docs/en/legal-and-compliance) describes the sign-in with a plan as meant for ordinary use
of Claude Code and its own apps, and tells developers who build on the Agent SDK to use API keys. It does not say how a
program of your own, for yourself, is seen. If that is too unclear for you, pass an API key with `env_pass`, or leave
Claude out with `enabled = false`.

## What it costs

Nothing besides your plans. A small job with a pull request takes five agent turns: the plan, its review, the code, its
review, and the text of the pull request. Every repair and every question adds some. Waiting for you, for CI or for
another agent takes none. `max_job_turns` limits each job, and `/status` shows the count.

The service itself uses little of your computer. The agent programs decide how much memory you need, see the
[benchmark](docs/benchmark.md).

## What is not verified

This needs accounts, hardware or a group that the tests do not have:

- **Agents with an account.** Codex 0.174.0 and OpenCode 2.4.5 were tried as real programs up to a merged pull request,
  but with an imitation of the model behind them. Claude's adapter and AGY 1.5 are not installed on the development
  machine, so these two were only tried as scripted imitations. How well the real models work together is not known.
- **A real Telegram group and a real GitHub repository.**
- **A Raspberry Pi, the systemd unit, a run of 24 hours.** On Linux only the automatic tests run.
- **A sandbox around the agents.** Their own rules and a folder of their own are no wall, see
  [security](docs/security.md).

[Verification](docs/verification.md) lists for every rule how it was shown.

Known limits:

- Everyone in `owner_user_ids` can approve everything. There are no roles.
- If the service or an agent dies while it writes, you decide whether the unfinished changes are used. They are never
  used or deleted silently.
- If the connection breaks while a message is sent, it is sent again, so it can appear twice. A topic is never created
  twice without asking you. `/status` always shows the true state.
- Only Codex tells how it is billed. Claude, OpenCode and AGY do not.
- One agent at a time writes in a job. To work in parallel, start several jobs.
- Checks build everything from scratch each time, see the [runbook](docs/runbook.md#checks).
- Repositories with submodules are not supported.

Left out on purpose: merging without you, deploying, a bot for each agent, files, pictures and voice, a web page, other
Git hosts than GitHub.

## Develop

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

The tests need no network and no accounts. `tests/integration` starts the real program against scripted agents and
imitations of Telegram and `gh`. [AGENTS.md](AGENTS.md) has the rules of this repository, and
[architecture](docs/architecture.md) explains the code.

With `codex` and `opencode` 2 installed, `cargo test --test e2e offline -- --ignored` tries the real programs, still
without an account and without a network.

More: [how the agents are connected, and why](docs/adr/0001-agent-integration.md), [research](docs/research.md),
[security](docs/security.md), [benchmark](docs/benchmark.md), [runbook](docs/runbook.md), [changes](CHANGELOG.md).

The Rust guides in `.agents/skills/` are for coding agents that work on this repository. They come from other projects
and keep their own licenses, see [SOURCES.md](.agents/skills/SOURCES.md).
