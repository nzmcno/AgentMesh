# Runbook

## Install as a service (Linux)

Take the file for your processor from the [releases](https://github.com/nzmcno/AgentMesh/releases) and unpack it, for
example on a Raspberry Pi with a 64-bit system:

```bash
curl -fsSLO https://github.com/nzmcno/AgentMesh/releases/latest/download/clawmesh-aarch64-unknown-linux-musl.tar.gz
```

```bash
tar -xzf clawmesh-aarch64-unknown-linux-musl.tar.gz && cd clawmesh-*-unknown-linux-musl
```

The unit and the program are in this folder:

```bash
sudo useradd --system --create-home --home-dir /var/lib/clawmesh --shell /bin/bash clawmesh
```

```bash
sudo install -m 755 clawmesh /usr/local/bin/clawmesh
```

```bash
sudo install -d -m 750 -o root -g clawmesh /etc/clawmesh
```

```bash
sudo install -m 644 clawmesh.service /etc/systemd/system/clawmesh.service
```

`clawmesh config example` prints a configuration to start from. Put yours in `/etc/clawmesh/config.toml`, and
`CLAWMESH_BOT_TOKEN=...` in `/etc/clawmesh/tokens.env`, without `export`. The token file belongs to root with mode 600:
systemd reads it, the agents cannot. A `GH_TOKEN` for pull requests goes there as well, if you do not use `gh auth
login`. Give it access to the one repository only.

Your projects have a folder of their own. Clone them there as the service user:

```bash
sudo install -d -o clawmesh -g clawmesh /srv/projects
```

Install the agent programs and sign in **as the service user**, for example:

```bash
sudo -iu clawmesh codex login
```

On a machine with 4 GB of memory or less, set `max_active_turns = 2` and a short `idle_session_seconds`. An idle
OpenCode process alone took up to 835 MB in the [benchmark](benchmark.md). `MemoryHigh` in the unit should fit the
machine as well.

Codex builds its sandbox with user namespaces. If its commands fail under this unit, look at `journalctl -u clawmesh`
before you loosen anything. The unit has **not been tested on a Linux machine yet**.

```bash
sudo systemctl enable --now clawmesh
```

To uninstall: `sudo systemctl disable --now clawmesh`, then delete the unit, `/usr/local/bin/clawmesh`, `/etc/clawmesh`
and the user with its home folder. Your projects keep the branches `job/…`.

## Check

| Command | Does |
|---|---|
| `clawmesh config check` | Reads the file and says what is wrong with it |
| `clawmesh doctor` | Folders, projects, checks, skills, token set, programs installed, protocol handshake. Sends no prompt and no message |
| `clawmesh doctor --online` | Also the bot and its rights in the group, your rights on GitHub, whether Git could push, and the plan of Codex |
| `clawmesh status`, `clawmesh status J-5` | The same as `/jobs` and `/status` |
| `clawmesh watch` | What is posted, then every new message. Ctrl-C ends it |
| `journalctl -u clawmesh` | Log. More with `RUST_LOG=debug` |

Commands need the same user and the same configuration file:

```bash
sudo -u clawmesh clawmesh --config /etc/clawmesh/config.toml status
```

`doctor --online` needs the tokens as well, and those only systemd can read:

```bash
sudo systemd-run --pty --wait --collect -p User=clawmesh -p EnvironmentFile=/etc/clawmesh/tokens.env -E PATH=/var/lib/clawmesh/.local/bin:/usr/local/bin:/usr/bin:/bin /usr/local/bin/clawmesh --config /etc/clawmesh/config.toml doctor --online
```

### Test of the programs without an account

Do this after every update of Codex or OpenCode. The real programs do whole jobs, with an imitation of the model behind
them. They get an empty home folder, so neither your settings nor your sign-in are used. It takes about two minutes,
because OpenCode repeats a request for over a minute when a limit is reached.

```bash
cargo build --example fake_agent && cargo test --test e2e offline -- --ignored
```

### Live test of the agents

This uses your accounts, about five turns of each plan. It checks an answer, a second question, continuing after a
restart, one of our tools, that a read-only turn cannot write, and cancelling. It works in an empty temporary folder and
uses neither Telegram nor GitHub. Like the test above it needs a copy of this repository and Rust.

```bash
CLAWMESH_LIVE_CONFIG=config.toml cargo test --test e2e accounts -- --ignored --nocapture
```

`CLAWMESH_LIVE_AGENTS=codex,opencode` limits it. Repeat it after updating an agent program. Keep `can_write = false` for
an agent that fails the writing check.

### First job with Telegram and GitHub

Use a test repository with branch protection and a small CI. Go through this once:

1. Two tasks in General give two topics. An answer in one does not appear in the other.
2. Stop and start the service while a job waits for your approval. The button still works.
3. Write from another account. Nothing happens.
4. Let a check fail. The job repairs it and reviews the new commit.
5. Approve a push and a merge, and compare the commit on GitHub with the one in the question.
6. Delete a topic. The bot asks in General what to do.

## When a job stops

| The topic says | What to do |
|---|---|
| *no agent can lead this job* | `/agents` shows why. Sign in on the host, or wait for the limit, then `/retry` |
| *It left unfinished changes on …*, with three buttons | An agent was interrupted while it wrote. Go on from there, or discard what it left |
| *still not right after 3 rounds of repairs*, or *the same problem came back* | Read `/tests`, `/review` and in a supervised job `/audit` and `/findings`, write what should be done, then `/retry` for one more round. A blocking audit cannot be accepted: if the plan asks for the wrong thing, tell the lead, which can go back to the plan |
| *no agent can audit this* | `/agents` shows why. Sign in on the host, or wait for the limit, then `/retry` |
| *Only Codex could audit this, and Codex wrote part of it* | Accept the audit, or `🔁 Another round` to ask again once another agent can work |
| *it has used its 60 agent turns* | `/retry` gives it 30 more |
| *you did not answer in time* | `/retry` asks again. An approval also ends after `approval_hours` if it was not used until then. A question of the lead goes back to it, and it decides as far as it may |
| something about GitHub, such as a conflict or a rule | Solve it on GitHub, then `/retry` |
| *pull request 5 shows commit …, which this job did not make* | Somebody pushed to the branch of the job. Put the branch back and use `/retry`, or finish it on GitHub and end the job with `/cancel` |
| *it changes files with which the programs of agents can be made to run things* | Look at `/diff` and the folder. `/retry` lets an agent take them out again. If they belong to the job, set `allow_agent_files = true` for the project and restart first |
| *it has no topic* | `/retry J-5` in General creates another one, `/bind J-5` in a topic takes that one |
| Nothing, because the topic is gone | General has a question. Let it create another topic, with the button or with `/retry J-5`, or write `/bind J-5` in one you made |

## Stop

`/pause` stops one job after its current turn, `/cancel` ends it. `systemctl stop clawmesh` ends the service and all
agents. After a start, reading turns begin again by themselves, and you are asked about a writer that was interrupted.
If the service was killed, the next start first ends the programs it left running. Messages you sent meanwhile are
answered; Telegram keeps them for 24 hours. If Git was killed halfway, the next step can wait up to a minute until its
lock is certainly abandoned.

`/cancel` during a push or a merge does not interrupt it. If its answer got lost, the program looks once more on GitHub
and tells you what it found.

## Where a job starts

For a project on GitHub the program fetches `base_branch` before each new job and starts from that commit. It keeps it
as `refs/clawmesh/<branch>`. Your own branches, and what `git status` says about them, stay as they are. So commits that
you have not pushed are not part of a job, and without a connection a new job cannot start.

## Checks

A check may be a script of the project, such as `argv = ["./scripts/test.sh"]`. The path counts from the top folder of
the commit that is checked. `check_sandbox` cannot be such a script, because agents could change it. A job may change
the script it is checked with, so such a change, and any change in `.github/`, is pointed out in the question about the
push. Look at it in `/diff` before you approve.

A run counts only for the command that is configured now. If you change `argv` or `check_sandbox` and restart, open
jobs run their checks again.

Each run gets a new folder with exactly the commit, and the folder is deleted afterwards; the output stays in
`artifact_dir`. So everything is built from scratch. On a small computer, two variables in `check_env_pass` save time if
they are set for the service: `CARGO_HOME` keeps downloads, `CARGO_TARGET_DIR` also what was built. The second one means
that a check no longer depends on the commit alone.

## Folders that are left over

The folder and the branch of a job stay, also after a merge, because only you know whether they are still needed.
Finished jobs can be cleaned up in the project with `git worktree list`, then `git worktree remove <path>` and `git
branch -d job/J-00005`.

## Backup and restore

The copy is consistent, also while the service runs. An existing file is not overwritten.

```bash
sudo -u clawmesh clawmesh --config /etc/clawmesh/config.toml backup /var/lib/clawmesh/backup-$(date +%F).sqlite3
```

To restore: stop the service, delete `state.sqlite3-wal` and `state.sqlite3-shm` next to the database, put the copy
there as `state.sqlite3`, start the service. The agents' own sessions and the folders of jobs are not part of the
backup. If a session is missing, the agent gets what is stored about the job instead.

**After restoring an older copy, look at every open job before you approve anything.** The copy does not know what was
pushed or merged since. New jobs get numbers after the last folder or branch that is there, so they do not meet what
jobs left that the copy does not know.

## Update

Make a backup, replace `/usr/local/bin/clawmesh`, restart. The database is upgraded at the start, after a copy has been
made next to it. An older program refuses a newer database. Update one agent program at a time and run `clawmesh
doctor`.

**From AgentMesh 0.1:** that was another program with several bots and another database. Nothing is taken over. Finish
its work first, then set up ClawMesh with a new folder.

## When something is wrong

| Symptom | Cause and remedy |
|---|---|
| Nothing happens when you write | Wrong `allowed_chat_ids` or `owner_user_ids`, or the bot is not an administrator. `clawmesh doctor --online` tells |
| The bot answers, but there is no topic | It may not manage topics, or topics are switched off in the group |
| Log: `TerminatedByOtherGetUpdates` | The same token is used by another program |
| *needs you to sign in on the host* | Sign in as the service user, not as yourself |
| Codex is refused because of its sign-in | `codex login` with the plan, or accept costs with `allow_api_key = true` |
| *the agent has no "…" mode* | The agent program renamed its modes. Adjust `read_only_mode` and `write_mode` |
| *another instance is using …* | The service is already running |
| *other users can open it* | A folder under `[storage]` was there before and is open to others. Choose one that only the service uses, or `chmod 700` it |
| Log: *an update was not stored* | Usually a full disk. Nothing is lost: Telegram sends the message again until it is stored |
| *git push would fail* | Git is signed in as somebody else, or the token may only read. `gh auth status` shows the account |
| CI never starts | The repository has no CI for pull requests. `allow_no_ci = true` accepts that, `required_ci` names what has to run |
