# Security

## What is protected from what

Agents, their answers, repository files, skills of a project, pull requests and everybody else in the group are not
trusted. The owner, the configuration file and the user account of the service are.

| Risk | Protection | Test |
|---|---|---|
| A stranger writes to the bot or taps a button | Only numeric user ids in `owner_user_ids`, only the allowed groups. Everything else is dropped without an answer | `strangers_have_no_effect`, `only_owners_in_an_allowed_group_get_through` |
| Something is pushed or merged that you did not see | An approval belongs to a hash of exactly what was asked: the commit, the branch, the target, and for a push also the title and text of the pull request. It can be used once and ends after `approval_hours` | `an_approval_is_only_for_the_commit_it_was_asked_about`, `an_approval_to_push_is_also_for_the_text`, `an_approval_to_push_does_not_keep`, `an_expired_approval_does_not_merge_at_the_last_moment` |
| An agent claims that tests passed or that you agreed | No step follows from what a model says. `clawmesh` runs the checks itself and asks GitHub itself | `no_evidence_is_ever_skipped`, `red_ci_never_leads_to_a_merge` |
| A review of other code counts | A review has to name the full commit it is about | `a_review_of_another_version_does_not_count` |
| An agent approves its own work | Such a review needs your consent | `a_review_of_ones_own_work_needs_the_owner` |
| A check passes because the change changed the check | Partly. A commit that changes a file a required check names, anything in `.github/`, or what defines `make`, `npm`, `cargo` or `pytest` (`Makefile`, `package.json`, `.cargo/config.toml`, `conftest.py` …) is pointed out to reviewers, the auditor and you. Other files a check reads, such as the tests or `Cargo.toml`, are not; reviewers and the auditor are told to look for weakened tests. A run counts only if it ran the command configured now | `a_change_of_what_the_checks_run_is_pointed_out`, `files_that_checks_run_are_found`, `a_run_of_another_command_than_the_configured_one_does_not_count`, `checks_that_keep_running_another_command_stop_the_job` |
| A finding disappears between two rounds of a supervised job | Findings get ids from the runtime. An audit that leaves an open one out, names one that does not exist, or calls one fixed in the commit it was found in, is refused. Only an agent that did not write the commit closes one; what only an author called fixed is shown to you as open | `every_finding_has_to_be_settled_by_somebody_independent`, `an_author_cannot_close_a_finding`, `a_finding_is_not_fixed_in_the_commit_it_was_found_in`, `a_review_stored_after_the_acceptance_is_not_accepted_with_it` |
| A supervised job goes on with an audit that is missing, old or wrong | The audit belongs to the commit and a digest of the plan, the required checks and every recorded run. It has to name each criterion of the plan once, and only checks that passed on this commit. Push, pull request and merge need it when they are decided and again when they are done. Only the task the workflow created can hand it in; nobody can delegate it. You can accept who audited, never what was found | `no_evidence_is_ever_skipped`, `new_evidence_for_the_same_commit_needs_a_new_audit`, `an_audit_that_does_not_fit_is_refused`, `blocking_evidence_wins_over_an_earlier_acceptance`, `nobody_can_accept_a_blocking_audit`, `nobody_can_delegate_the_audit`, `only_the_auditor_hands_in_an_audit`, `a_merge_needs_an_audit_of_the_evidence_as_it_is_then` |
| The merge goes wrong, or its answer gets lost | GitHub is told which commit it must be (`--match-head-commit`). Afterwards the program looks whether it really is merged, also after `/cancel` | `a_merge_whose_answer_got_lost_is_looked_up`, `nobody_is_left_in_doubt_about_a_merge` |
| A commit of somebody else gets into the pull request | The job stops if the pull request shows a commit it did not make, or comes from a copy of the repository | `only_a_green_pull_request_with_this_commit_passes`, `a_pull_request_from_a_copy_is_not_ours` |
| A push goes to another place | The sign-in of `gh` is offered to Git for its own server only. The addresses for reading and for pushing must both be the configured repository. Never with force | `a_remote_has_to_be_the_configured_repository`, `a_push_is_repeatable_and_never_forced`, `git_signs_in_through_gh_if_it_has_nothing_else` |
| An agent does something harmful during a turn | Reading, and for a writer editing, inside its folder is allowed. Edits in other turns are refused. Every command and everything unclear asks you, also a path that a program could read in another way, such as one that begins with `~` | `only_harmless_requests_pass_without_the_owner`, `containment_follows_symlinks_and_refuses_files_that_run_things` |
| You approve more than you read | Hidden characters are spelled out. A request that is too long to show or contains a credential is refused, and so is everything after five open questions in one turn. A plan or text that does not fit is refused instead of cut. A permission is for one request, for a few minutes. "Always allow" is never chosen | `a_permission_is_given_once_by_the_owner_for_one_thing`, `an_agent_cannot_bury_the_owner_in_questions`, `nothing_hides_in_what_the_owner_reads`, `a_text_to_decide_about_is_readable_to_the_end`, `a_plan_is_shown_to_the_last_word_or_refused`, `the_owner_sees_all_of_a_request` |
| An agent goes around a gate | `git push`, `gh pr merge`, `gh api`, `sudo` and the like are refused at once. Agents do not get `GH_TOKEN` or the SSH agent | `commands_around_the_gates_are_refused_at_once` |
| An agent answers for you | `clawmesh say` cannot answer a question, neither with `/approve` nor by writing the answer | `only_a_person_in_telegram_answers_a_question` |
| An agent plants something that runs later | Git works in a folder only as long as it is the worktree that was made for the job, and never with settings, hooks or repositories from inside it. Changes to the folders and files with which agent programs start things, such as `.claude`, `.mcp.json` or `opencode.json`, always need your permission and are not committed unless the project has `allow_agent_files = true` | `settings_that_an_agent_made_are_never_used`, `the_folder_of_another_job_is_not_ours`, `files_for_the_programs_of_agents_are_found`, `containment_follows_symlinks_and_refuses_files_that_run_things` |
| A project brings settings that start programs or switch off questions | The settings of a project are not used: Codex is told that the folder is not trusted, Claude and OpenCode get only yours. Shown with the real Codex and OpenCode; for Claude only that its adapter is told so | `codex_starts_nothing_that_a_project_names`, `opencode_starts_nothing_that_a_project_names`, `a_message_becomes_a_merged_pull_request` |
| A check passes because of something that is not in the commit | Checks run in a folder of their own that shows the commit and nothing else, not even files that Git ignores | `a_shown_commit_has_no_ignored_files_either` |
| An agent reaches another job | Each agent process has its own secret for the tools. Job, agent and task follow from it and not from what it says | `the_secret_decides_who_is_calling`, `jobs_do_not_hear_each_other` |
| Text from a file or a page gives orders | It is marked as data in every prompt and cannot end the mark. The same goes for what an agent wrote, wherever it comes back. It can at most mislead a model, and the model cannot decide anything | `data_cannot_leave_its_mark`, `forwarded_text_is_data`, `what_agents_write_is_data_wherever_it_comes_back` |
| A skill of a project changes the rules | It counts only after you approved exactly this version. It is text and cannot give permissions. Its scripts are not run | `a_skill_of_the_project_counts_only_after_the_owner_has_seen_it` |
| Two agents write at the same time, or one builds on leftovers | One writer for each job. Changes that are not committed stay until you have said what happens to them, also if the job was cancelled in between | `only_one_agent_writes_at_a_time`, `an_interrupted_writer_is_not_repeated_without_asking`, `what_a_cancelled_writer_left_is_not_built_on_silently` |
| Agents keep each other or the service busy without end | Limits for tasks, depth, rounds and turns of each job, and for connections of each agent process. An error in one job stops that job only | `delegation_has_limits`, `a_job_has_a_budget`, `one_process_cannot_take_all_connections`, `a_broken_job_does_not_stop_the_others` |
| A secret gets out | Child processes get a short list of variables and never the bot token. Known secrets and things that look like one are removed from logs, posts and stored text. | `the_environment_is_an_allowlist`, `hides_registered_and_well_known_secrets`, `hides_private_keys` |
| A secret is pushed | Every commit of the job is looked through, also one that a later commit undoes, and the messages of commits. What looks like a credential is shown before you approve the push | `added_credentials_are_pointed_out`, `credentials_cannot_look_like_something_else` |
| A program stays behind | Each agent and each check has its own process group, which is ended as a whole. If the service was killed, its next start ends what it left | `cancel_ends_the_turn_and_everything_the_agent_started`, `a_new_start_ends_only_what_the_last_one_left_behind` |
| Your uncommitted work is touched | Agents work in folders of their own on a branch of their own. Your checkout and your branches are not changed | `changes_land_on_the_branch_of_the_job_only` |

The program does not start with options such as `--dangerously-skip-permissions`, with a home folder or `/` as a
project, with checks that have neither a sandbox nor your consent, or with a configuration that switches off the
approval of merges.

## What is not protected

**An agent that does not ask is not stopped by this program.** The rules above apply to what an agent asks for. The rest
depends on the agent itself and on the operating system:

| Agent | Limit in a read-only turn | Relies on |
|---|---|---|
| Codex | Its own sandbox, `read-only` and without network | Codex |
| Claude | `plan` mode | Claude's adapter |
| OpenCode 2 | Its `reader` mode from the example: no edits, and it asks before commands and before it uses the network. Whatever the example does not name is forbidden, because some tools of OpenCode never ask | OpenCode |
| AGY | Not checked | AGY. Leave `can_write = false` until you have |

- **A folder is not a sandbox.** An agent that ignores its own limits can read and change whatever its user account can:
  its own sign-in, the sign-in of `gh`, and the database of this service, where approvals are stored. Use an account of
  its own without other secrets, as in the [runbook](runbook.md), leave `can_write` and commands to agents whose sandbox
  you trust, and use only projects that may be sent to the providers.
- **Checks run code that agents wrote,** with the rights of the service, unless you set `check_sandbox`. They get the
  same short list of variables as agents.
- **If you approve a command, it runs** with the rights of the service account.
- **The branch protection of GitHub is the last word.** Turn it on for the target branch: required checks, no direct
  pushes, no exceptions for administrators. The program never asks GitHub for an exception.
- **OpenCode 1 is refused.** It runs plugins from a project's `.opencode` folder even with
  `OPENCODE_DISABLE_PROJECT_CONFIG` set. Version 2.4.5 does not. A program that does not say its version is refused as
  well (`an_agent_version_that_is_not_safe_gets_no_prompt`).
- **A program that starts its own session** (`setsid`) leaves the process group. systemd still ends it when the service
  stops, `/cancel` does not.
- **`clawmesh say` speaks as you.** Whoever runs as the same user can use it, so also a command of an agent that you
  allowed. What it says is posted in the group. It can start a job or write to an agent, but it cannot answer a
  question.
- **A cache for checks is a way around the clean folder.** If you pass on `CARGO_TARGET_DIR` or a similar variable, what
  one commit has built can be used for the next. Do that only if the time matters more.
- **Telegram groups are not end-to-end encrypted.** Telegram can read everything posted there, also plans and parts of
  your code.

## Stored data

The database, the output of checks and the folders of jobs are readable only by the service account. The database holds
the jobs, what was said, plans, reviews and session ids in plain text, but no token and no sign-in. Finished jobs are
deleted after `retention_days` (90), but their branches and folders stay. A backup contains the same data, so protect it
in the same way. The agent programs keep their own session files, which this program does not delete.

## Dependencies

`cargo audit` runs when the dependencies change and once a week. It knows no vulnerability in the versions used (16
December 2026). One notice is open: `chrono`, which `teloxide-core` needs for Telegram dates, is no longer maintained
([RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543)). It cannot be removed from here.
