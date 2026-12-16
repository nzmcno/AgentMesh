# Security

## What is protected from what

| Risk | Protection | Test |
|---|---|---|
| A stranger writes to the bots or taps a button | Only numeric user ids in `owner_ids`, only the configured group, no bots. Everything else is dropped without an answer | `strangers_and_other_groups_are_ignored`, `only_owners_in_the_group_get_through` |
| An agent does something harmful | Reading inside the workspace is allowed, and in `/implement` also editing inside its worktree. Edits in all other turns are refused. Every command and everything unclear asks you | `only_harmless_requests_pass_without_the_owner` |
| A tap approves something else than you read | An approval is tied to the message, the exact request, one use and a time limit. A request too long to show completely is refused | `an_approval_is_bound_to_the_owner_the_message_and_one_use` |
| Text from an agent, a file or a web page gives orders | Such text can only be displayed, or trigger the few listed team actions. It cannot give permissions. Forwarded messages are never commands | `a_message_cannot_fake_another_sender` |
| Agents talk to each other without end | One budget of turns and minutes per request of yours | `endless_broadcasting_hits_the_budget` |
| A bot token reaches an agent | Agents and all other child processes get a short list of environment variables. Tokens are never stored and are removed from logs | `a_message_goes_to_the_named_agent_and_its_own_bot_answers` |
| An agent leaves programs running | Each agent has its own process group, which is ended as a whole | `stop_ends_the_turn_and_everything_the_agent_started` |
| A file name leads out of the workspace | Links are followed to the real place. Git's own files never count as inside, because changing them can run code | `containment_follows_symlinks_and_refuses_git_files`, `what_counts_as_inside_really_is` |
| Your uncommitted work is overwritten | Agents write in a separate worktree. Your checkout and your branches are not touched | `an_implementation_is_reviewed_on_its_own_branch` |

The program refuses to start with options such as `--dangerously-skip-permissions`, with a home directory or `/` as a
project, and with a bot token in an agent's environment.

## What is not protected

**The permission rules depend on the agent asking.** They apply to what an agent asks for. An agent that acts without
asking is stopped only by its own sandbox and by the operating system:

| Agent | Limit in a read-only turn | Still relies on |
|---|---|---|
| Codex | Its own sandbox, set to `read-only` without network | Codex |
| Claude | `plan` mode | The Claude agent itself |
| OpenCode 2 | Its `reader` mode from the example config: no edits, and it asks before everything but reading | OpenCode itself |
| AGY | Its own defaults, **not verified** | AGY. `can_write = false` until you have checked it |

- **Agents can read what their user account can read**, including their own sign-in files. Use a separate account
  without other secrets, and only projects that may be sent to the providers. The systemd unit in the
  [runbook](runbook.md) hides other home directories and makes the system read-only.
- **OpenCode 1 is not safe here.** It runs plugins from a project's `.opencode` folder even with
  `OPENCODE_DISABLE_PROJECT_CONFIG` set. Version 2.5.1 did not, and did not start the project's MCP servers either.
- **A worktree is not a sandbox.** It separates changes, nothing else.
- **A program that starts its own session** (`setsid`) leaves the process group. systemd still ends it when the service
  stops, `/stop` does not.
- **Telegram groups are not end-to-end encrypted.** Telegram can read everything posted there.
- **Approving a command is trusting it.** It runs with the rights of the service account.

## Stored data

`state/team.db` holds all messages, decisions, notes and session ids in plain text, in a folder only the service
account can open. Finished tasks are deleted after `retention_days` (90). Decisions and notes stay until you delete
them; `/memory forget` removes a note. Backups contain the same data, so protect them in the same way. The agent
programs keep their own session files, which this program does not delete.

## Dependencies

`cargo audit` runs on every push. It knows no vulnerability in the versions used (16 December 2026). One notice is
open: `chrono`, which `teloxide-core` needs for Telegram dates, is no longer maintained
([RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543)). It cannot be removed from here.
