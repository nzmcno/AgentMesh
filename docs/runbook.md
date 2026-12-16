# Runbook

## Install as a service (Linux)

Build on the machine itself or on one with the same processor: `cargo build --release`. On a Raspberry Pi use a 64-bit
system.

```bash
sudo useradd --system --create-home --home-dir /var/lib/agent-team --shell /bin/bash agent-team
```

```bash
sudo install -m 755 target/release/team /usr/local/bin/team
```

```bash
sudo install -d -m 750 -o root -g agent-team /etc/agent-team
```

On a machine with 4 GB of memory or less, set `max_live_processes = 2` and a short `idle_timeout_secs`. An idle OpenCode
process alone took up to 835 MB in the [benchmark](benchmark.md). `MemoryHigh` below should fit the machine as well.

Put the config in `/etc/agent-team/config.toml` and the tokens in `/etc/agent-team/tokens.env`, one `NAME=value` per
line. The token file belongs to root with mode 600: systemd reads it, the agents cannot.

Install the agent programs and sign in **as the service user**, for example:

```bash
sudo -iu agent-team codex login
```

`/etc/systemd/system/agent-team.service`:

```ini
[Unit]
Description=Agent team
Wants=network-online.target
After=network-online.target

[Service]
User=agent-team
EnvironmentFile=/etc/agent-team/tokens.env
# Where the agent programs are installed.
Environment=PATH=/var/lib/agent-team/.local/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=/usr/local/bin/team serve --config /etc/agent-team/config.toml
Restart=on-failure
RestartSec=10
TimeoutStopSec=30
# Ends everything the agents started, also what left their process group.
KillMode=control-group
UMask=0077
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=tmpfs
PrivateTmp=true
# The state, and the projects. Git writes worktree data into a project's .git.
ReadWritePaths=/var/lib/agent-team /srv/projects
MemoryHigh=2G

[Install]
WantedBy=multi-user.target
```

Codex builds its sandbox with user namespaces. If its commands fail under this unit, check
`journalctl -u agent-team` before loosening anything. This unit has **not been tested on a Linux machine yet**.

```bash
sudo systemctl enable --now agent-team
```

## Check

| Command | Does |
|---|---|
| `team doctor` | Config, state folder, tokens set, programs installed, protocol handshake. Sends no prompt and no message |
| `team doctor --account` | Also asks Codex whether it uses a ChatGPT plan or an API key |
| `/status` in the group | Running tasks, what each agent is doing, waiting turns, posts that may be missing |
| `journalctl -u agent-team` | Log. More detail with `RUST_LOG=debug` |

### Live test of the agents

This uses your accounts, about four turns of each plan. It checks an answer, continuing after a restart, that a
read-only turn cannot write, and cancelling. It works in an empty temporary folder and does not use Telegram.

```bash
TEAM_LIVE_CONFIG=config.toml cargo test --test live -- --ignored --nocapture
```

Repeat it after updating an agent program. Keep `can_write = false` for an agent that fails the writing check.

## From the command line

As the service user, also while the service runs:

| Command | Does |
|---|---|
| `team say "<text>"` | The same as writing it in the group, commands included. `--topic <id>` for another topic |
| `team watch` | The newest messages of all rooms, and then each new one. Ctrl-C ends it |

```bash
sudo -u agent-team team say "@codex summarise the failed build" --config /etc/agent-team/config.toml
```

If the service is not running, the text is kept and handled at the next start.

## Stop

`/stop` ends the tasks of one chat or topic, `/pause` keeps new turns from starting anywhere. `systemctl stop
agent-team` ends the service and all agents.

After a restart, turns that were running are reported as interrupted and **not** repeated. The exceptions are in `/work`
and `/implement`: a helper goes on, once, after looking at what is in its folder, and turns that only plan or review
start again. If Git was killed halfway, the next start can wait up to a minute until its lock is certainly abandoned.
Waiting turns continue, and messages you sent meanwhile are answered (Telegram keeps them for 24 hours).

`writable`, `can_write` and `enabled` are read at the start. Taking one away also counts for work that is under way.

## Backup and restore

The copy is consistent, also while the service runs. An existing file is not overwritten.

```bash
sudo -u agent-team team backup /var/lib/agent-team/backup-$(date +%F).db --config /etc/agent-team/config.toml
```

To restore: stop the service, delete `team.db-wal` and `team.db-shm` in the state folder, put the copy there as
`team.db`, start the service. The agents' own sessions are not part of the backup. If one is missing, the agent gets a
summary of the chat instead and you are told.

## Update

Make a backup, replace `/usr/local/bin/team`, restart. The database is upgraded at the start; an older program refuses
a newer database. Update one agent program at a time and run `team doctor`.

## When something is wrong

| Symptom | Cause and remedy |
|---|---|
| Nothing happens when you write | `chat_id` or `owner_ids` is wrong, or privacy mode is on for the receiving bot. After switching it off, remove the bot from the group and add it again |
| Log: `TerminatedByOtherGetUpdates` | The same token is used by another program |
| "needs you to sign in on the host" | Sign in as the service user, not as yourself |
| "Codex uses a … sign-in, not a ChatGPT plan" | `codex login` with the plan, or accept costs with `allow_api_key = true` |
| "the agent has no … mode" | The agent program renamed its modes. Adjust `read_only_mode` and `write_mode` |
| "hit a usage limit" | Wait, or ask another agent. Nothing is retried on its own |
| "N message(s) may not have reached Telegram" | The connection broke while sending. Look in the chat; the text is in the database |
| "another instance is using …" | The service is already running |
| Nothing arrives in the inner or the reports room | Wrong `chat_id` or `topic_id`, or a bot is not in that group. The log names the error, `/status` counts the messages |
| A helper waits although nothing runs | `/status` says what for. Each agent has one helper at a time in a project |
| A worktree is left over | Folders of merged parts are removed. The one of the whole job stays, and those of parts that failed: `git worktree list` in the project, then `git worktree remove <path>` |
