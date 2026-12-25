# What is shown, and how

Three kinds of evidence, from strong to weak:

- **Real program:** the installed `codex` 0.174.0 and `opencode` 2.4.5 run as in the service. Only the model behind them
  is an imitation on the same computer. No account, no network. `cargo test --test e2e offline -- --ignored`
- **Scripted:** the real service, real Git and a real database, with scripted agents and imitations of Telegram and
  `gh`. `cargo test`
- **Open:** needs an account, a program or hardware that was not there. Nothing is claimed about it.

## The agent programs

| | Codex 0.174.0 | OpenCode 2.4.5 | Claude | AGY |
|---|---|---|---|---|
| Start, handshake, `doctor --online` | real program | real program | scripted | scripted |
| New session, second question | real program | real program | scripted | scripted |
| Same session after a restart | real program | real program | scripted | scripted |
| New session if the old one is gone | real program | real program | scripted | scripted |
| Our tools over MCP | real program | real program | scripted | off |
| A permission allowed and refused | real program | real program | scripted | scripted |
| The settings of a project start nothing | real program | real program | told so, not tried | not known |
| Reading turns change nothing | real program | real program | scripted | scripted |
| Cancel | real program | real program | scripted | scripted |
| Limit reached, not signed in | real program | real program | scripted | scripted |
| Ends with the service, also after `kill -9` | real program | real program | scripted | scripted |
| A whole job, as writer and as reviewer | real program | real program | scripted, also as lead | scripted |
| Sign-in with a plan, answers of a real model | open | open | open | open |

Claude needs `claude-agent-acp` and AGY at least version 1.5.28. Neither is on the development machine. Both use the
same client as OpenCode, so *scripted* stands for this client, and not for what these two programs really do.

What the real programs taught us is in [research](research.md#behaviour-that-shaped-the-code). Five things were wrong
before they were tried: Codex started programs that a project named in its own settings, OpenCode made a Git worktree
without asking, the tools of ClawMesh were missing in the first answer of Codex, a refused sign-in of Codex looked like
any other error, and one refused request ended the whole turn of OpenCode.

## The rules of a job

| Situation | What has to hold | Tests |
|---|---|---|
| A task in General | One job with one topic, and no agent before both are stored | `a_message_becomes_a_merged_pull_request`, `a_job_without_a_topic_waits_until_it_has_another_one` |
| Telegram sends an update twice | It counts once | `an_update_that_comes_twice_counts_once` |
| An update cannot be stored, or the numbers begin again | It is not lost | `an_update_that_cannot_be_stored_is_not_forgotten`, `update_numbers_may_start_again_lower`, `a_commit_survives_a_power_cut` |
| A job follows on a merge | It starts from what is on GitHub, and no branch of yours moves | `the_next_job_starts_from_what_was_merged` |
| You reply to an agent | It goes to the one who wrote that | `a_reply_goes_to_whoever_wrote_what_it_answers`, `a_reply_names_the_agent_only_if_our_bot_wrote_it` |
| Two jobs at a time | Neither hears of the other | `two_jobs_run_next_to_each_other_and_stay_apart`, `jobs_do_not_hear_each_other` |
| `/new` in the topic of a job | Another job and topic, the old one stays as it is | `new_inside_a_job_starts_another_one` |
| Claude is missing or at its limit | The next agent of the list leads | `the_next_agent_leads_when_one_is_missing_or_at_its_limit` |
| No agent is there | The job waits and says why | `without_any_agent_the_job_waits_and_says_why` |
| The lead changes or drops out | The next one gets everything that is stored | `another_lead_takes_over_with_all_that_is_known`, `a_lead_that_comes_back_hears_what_happened_since` |
| A writer is interrupted | You decide what happens to its changes | `an_interrupted_writer_is_not_repeated_without_asking`, `the_programs_end_with_a_service_that_was_killed_and_the_job_goes_on` |
| A stranger writes or presses a button | Nothing happens | `strangers_have_no_effect` |
| One agent asks another | The question and the answer arrive, and are stored | `agents_ask_each_other_and_the_topic_stays_readable` |
| An agent reaches for another job | Refused | `jobs_do_not_hear_each_other`, `the_secret_decides_who_is_calling` |
| A skill or a file gives orders | It stays text and permits nothing | `a_skill_of_the_project_counts_only_after_the_owner_has_seen_it`, `what_agents_write_is_data_wherever_it_comes_back`, `settings_that_an_agent_made_are_never_used` |
| Two want to write | One waits | `only_one_agent_writes_at_a_time` |
| The job waits for you | Nobody writes meanwhile | `nobody_writes_while_the_job_waits_for_the_owner` |
| You ask an agent and then change the mode | The answer still comes | `a_question_to_an_agent_is_not_lost_when_the_plans_change`, `a_council_replaces_the_plan_that_is_being_made` |
| You reject a plan | Nobody carries it out | `a_rejected_plan_is_made_again_and_never_implemented` |
| A review finds something serious | It is repaired and reviewed again | `findings_are_repaired_and_the_new_commit_is_reviewed_again`, `a_weak_review_does_not_hide_its_findings`, `accepted_findings_are_not_repaired_again` |
| A check fails | No push, and a limited number of repairs | `a_failing_check_is_repaired_before_anything_is_pushed`, `the_same_failure_twice_stops_the_job` |
| A supervised job has a reviewed and tested commit | Nothing follows before an independent audit of it passed: no end, no push question, no pull request, no merge. Other modes are not audited | `a_local_supervised_job_ends_only_after_an_independent_audit`, `a_supervised_job_asks_to_push_only_after_its_audit`, `other_modes_are_not_audited`, `a_supervised_job_is_audited_before_anything_follows`, `other_modes_need_no_audit` |
| The audit finds something, or approves with a gap | It is repaired within the same rounds, and the new commit is reviewed, checked and audited again. The same findings twice stop the job | `what_the_audit_finds_is_repaired_and_everything_is_done_again`, `an_approval_that_contradicts_the_findings_blocks`, `the_same_findings_twice_stop_the_job`, `an_audit_passes_only_without_anything_that_blocks` |
| An audit skips a criterion, names a check that did not pass, or is about other evidence | Refused, and asked again; an audit of evidence that changed meanwhile does not count, also not for a merge that was already approved | `an_audit_that_does_not_fit_is_refused`, `an_audit_has_to_be_complete_and_consistent`, `new_evidence_for_the_same_commit_needs_a_new_audit`, `an_audit_that_stops_fitting_during_its_turn_does_not_count`, `a_merge_needs_an_audit_of_the_evidence_as_it_is_then` |
| A finding of an earlier round | Every audit settles it by its id; still open after a repair stops the job like any problem that comes back. A finding of a code review that the owner accepted is closed, and keeps its id | `every_finding_has_to_be_settled_by_somebody_independent`, `an_author_cannot_close_a_finding`, `a_finding_is_not_fixed_in_the_commit_it_was_found_in`, `a_closed_finding_is_not_asked_about_again`, `findings_the_owner_accepted_are_not_settled_again`, `a_review_stored_after_the_acceptance_is_not_accepted_with_it`, `the_same_audit_has_the_same_fingerprint` |
| A check ran another command than the configured one, or the commit changes what a check runs | An old run is run again as configured and marked where it is shown; a check that keeps running something else stops the job; the change is pointed out | `a_run_of_another_command_than_the_configured_one_does_not_count`, `checks_that_keep_running_another_command_stop_the_job`, `only_a_run_of_the_configured_command_is_current`, `a_change_of_what_the_checks_run_is_pointed_out`, `files_that_checks_run_are_found` |
| Somebody else than the auditor of the workflow hands in an audit | Refused; nobody can delegate one | `only_the_auditor_hands_in_an_audit`, `nobody_can_delegate_the_audit` |
| A whole supervised job through the real program, in which the plan review and the first audit find something | The lead, the writer and the next auditor are given what was found by the runtime; nobody copies it. It ends merged, with the audit in the push question | `a_supervised_job_goes_through_findings_without_anybody_copying_them` |
| Findings asked for | `/findings` lists them by id, open ones first, with what became of each, also from General; other modes say they have none | `what_the_audit_finds_is_repaired_and_everything_is_done_again`, `findings_are_only_numbered_in_supervised_jobs` |
| A finding is reported again, or was closed | It keeps its id and counts as the same problem; the next code reviewer sees only open ones of earlier commits | `a_finding_reported_again_keeps_its_id`, `a_code_reviewer_is_not_shown_what_was_closed` |
| The service is killed at any moment of a supervised job | It ends merged, and what was merged had a passing audit of its commit | `a_supervised_job_survives_a_crash_at_any_moment` |
| Random jobs, with agents that fail, lie and delegate | A supervised job publishes and ends only with a passing audit of its current evidence, read from what is stored | `every_job_can_go_on_and_reach_its_end` |
| Only an author can audit, or the owner accepted that once | You decide who audited, never what was found. A stopped job gets one more round from `/retry`, also with `max_repair_rounds = 0` | `an_audit_by_an_author_needs_the_owner_and_only_for_that`, `a_weak_audit_can_be_asked_for_again`, `blocking_evidence_wins_over_an_earlier_acceptance`, `nobody_can_accept_a_blocking_audit`, `a_job_without_repairs_gets_one_on_retry` |
| The commit changes after its review | Review, checks and approval are needed again | `a_review_of_another_version_does_not_count`, `red_ci_is_repaired_and_needs_a_new_approval_to_push` |
| CI is red, or does not come | No merge | `red_ci_never_leads_to_a_merge`, `ci_that_never_starts_stops_the_job`, `only_a_green_pull_request_with_this_commit_passes`, `a_run_that_a_newer_one_replaced_does_not_count` |
| An approval is for an old commit | It does not count | `an_approval_is_only_for_the_commit_it_was_asked_about`, `an_old_approval_does_not_merge` |
| Nobody knows whether the merge worked | GitHub is asked before anything else | `a_merge_whose_answer_got_lost_is_looked_up`, `a_merge_that_was_given_up_is_looked_up_when_the_job_is_cancelled` |
| The topic is gone, Telegram is slow | Nothing is lost, and the job gets another topic | `a_deleted_topic_keeps_the_job_until_there_is_another_one`, `a_topic_of_the_owners_choice_lets_the_job_go_on`, `posts_survive_rate_limits_and_refusals` |
| Cancel | The agent and everything it started end, the work is kept | `cancel_ends_the_turn_and_everything_the_agent_started`, `what_a_cancelled_writer_left_is_not_built_on_silently` |
| The service dies at any moment | The job comes to its end, and nothing happens twice | `a_job_survives_a_crash_at_any_moment`, `every_job_can_go_on_and_reach_its_end` |
| An older copy of the database is put back | No number is used twice | `a_number_is_not_used_again_after_a_backup_was_put_back` |
| An agent knows no skills | They are part of what it is told | `a_skill_of_the_project_counts_only_after_the_owner_has_seen_it` |
| The end of a job | Commit, reviews, checks and what is left to worry about | `a_message_becomes_a_merged_pull_request` |

## Open

- Real accounts of all four agents: `cargo test --test e2e accounts -- --ignored`, see the [runbook](runbook.md)
- A real Telegram group and a real GitHub repository
- A Raspberry Pi, the systemd unit, and a run of 24 hours
