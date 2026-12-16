//! Shared work, from the goal to one branch: what happens when a turn or a Git
//! job ends. Who may start and who has to wait is decided in [`crate::work`].

use anyhow::{Context as _, Result};
use std::collections::BTreeSet;

use super::{Effect, Flow, Request, RootData, TurnInfo, root_data};
use crate::actions::{Action, Reply, Verdict};
use crate::model::{COORDINATOR, DeliveryState, Kind, Mode, OWNER, Room, TaskState, clip, list, short};
use crate::store::{self, Conversation, Message, Task};
use crate::work::{FINAL, Part, Stage, Step, Work};
use crate::workspace::{Commit, Done, Job as GitJob, Worktree};

/// Attempts to bring a part together with the others.
const MAX_CONFLICTS: u32 = 2;

impl Flow<'_> {
    // ---- sharing out ------------------------------------------------------------

    /// Who takes part, or why the work cannot start.
    pub(super) fn new_work(
        &self,
        conv: &Conversation,
        agents: &[String],
        goal: &str,
        request: Request,
    ) -> Result<Work, String> {
        let project = &conv.project;
        if !self.env.cfg.projects.get(project).is_some_and(|p| p.writable) {
            return Err(format!(
                "Project {project} is read-only. Set writable = true in the config to allow /work and /implement."
            ));
        }
        let writer = match request {
            Request::Implement => agents.first().filter(|a| self.can_write(project, a)),
            _ => agents.iter().find(|a| self.can_write(project, a)),
        };
        let Some(writer) = writer else {
            let who = if request == Request::Implement { &agents[..1] } else { agents };
            return Err(format!("{} may not write (can_write = false in the config).", who.join(", ")));
        };
        Ok(match request {
            Request::Implement => Work::single(writer, &agents[1..], goal),
            _ => Work::shared(writer, agents.to_vec()),
        })
    }

    pub(super) fn begin_work(&mut self, root: &Task, data: &mut RootData) -> Result<()> {
        let Some(mut work) = data.work.take() else { return Ok(()) };
        if work.stage == Stage::Preparing {
            self.prepare_branch(root)?;
        } else if work.agents.len() == 1 {
            self.ask_for_plan(root, &mut work, None)?;
        } else {
            let m = Message::new(&root.conversation_id, OWNER, Kind::SplitRequest, &root.description)
                .root(&root.id)
                .to(&work.agents);
            self.ask_agents(&m, &work.agents)?;
            let text = format!("{} share this out. {} writes the plan.", work.agents.join(", "), work.lead);
            self.notice(&root.conversation_id, Some(&root.id), text)?;
        }
        self.save_work(root, data, work)
    }

    fn save_work(&self, root: &Task, data: &mut RootData, work: Work) -> Result<()> {
        data.work = Some(work);
        self.save_data(root, data)
    }

    /// An agent said how it would divide the work, or could not.
    pub(super) fn split_turn(&mut self, root: &Task, t: &TurnInfo, reply: Option<&Reply>) -> Result<()> {
        let mut data = root_data(root)?;
        let Some(mut work) = data.work.take().filter(|w| w.stage == Stage::Sharing) else { return Ok(()) };
        let view = reply.map(|r| if r.text.is_empty() { "(no opinion)".into() } else { r.text.clone() });
        if let Some(text) = &view {
            self.post(&Message::new(&root.conversation_id, &t.agent, Kind::Split, text).root(&root.id), Room::Inner)?;
        }
        work.views.insert(t.agent.clone(), view);
        if work.views.len() < work.agents.len() {
            return self.save_work(root, &mut data, work);
        }
        // Whoever could not answer now will not be able to plan or build either.
        let absent: Vec<String> = work.views.iter().filter(|(_, v)| v.is_none()).map(|(a, _)| a.clone()).collect();
        work.agents.retain(|a| !absent.contains(a));
        if !work.agents.contains(&work.lead) {
            let Some(lead) = work.agents.iter().find(|a| self.can_write(&root.project, a)) else {
                return self.finish(root, TaskState::Failed, "Stopped: nobody is left who could do this.");
            };
            work.lead = lead.clone();
        }
        self.ask_for_plan(root, &mut work, None)?;
        self.save_work(root, &mut data, work)
    }

    fn ask_for_plan(&self, root: &Task, work: &mut Work, problem: Option<&str>) -> Result<()> {
        work.stage = Stage::Planning;
        let limit = self.env.cfg.limits.max_parts;
        let mut body = format!("Write the plan for this goal:\n{}\n", root.description);
        body.push_str(&format!(
            "\nTaking part: {}.\nAt most {limit} parts.\n",
            self.roster(&root.project, work.agents.iter()).join(", ")
        ));
        for (agent, view) in &work.views {
            if let Some(text) = view {
                body.push_str(&format!("\n--- How {agent} would share it out\n{}\n", clip(text, 2_500)));
            }
        }
        if let Some(problem) = problem {
            body.push_str(&format!("\nYour last plan cannot be used: {problem}. Send a corrected one.\n"));
        }
        let m =
            Message::new(&root.conversation_id, COORDINATOR, Kind::PlanRequest, body).root(&root.id).to(&[&work.lead]);
        self.ask_agents(&m, std::slice::from_ref(&work.lead))
    }

    pub(super) fn plan_turn(&mut self, root: &Task, t: &TurnInfo, reply: Option<Reply>) -> Result<()> {
        let mut data = root_data(root)?;
        let Some(mut work) = data.work.take().filter(|w| w.stage == Stage::Planning) else { return Ok(()) };
        let problem = match reply {
            None => {
                // It cannot work at the moment, so somebody else takes the lead.
                work.agents.retain(|a| *a != t.agent);
                match work.agents.iter().find(|a| self.can_write(&root.project, a)) {
                    Some(lead) => work.lead = lead.clone(),
                    None => {
                        return self.finish(root, TaskState::Failed, "Stopped: nobody is left who could plan this.");
                    }
                }
                None
            }
            Some(reply) => {
                let parts = reply.actions.into_iter().find_map(|a| match a {
                    Action::PlanWork { parts } => Some(parts),
                    _ => None,
                });
                let limit = self.env.cfg.limits.max_parts;
                let made = parts
                    .ok_or_else(|| "it has no plan_work block".to_owned())
                    .and_then(|parts| work.plan(parts, limit, |a| self.can_write(&root.project, a)));
                match made {
                    Ok(()) => {
                        let text = format!("{}\n\n{}", reply.text, plan_text(&work));
                        let plan = Message::new(&root.conversation_id, &t.agent, Kind::Plan, text.trim_start());
                        self.post(&plan.root(&root.id), Room::Main)?;
                        self.prepare_branch(root)?;
                        return self.save_work(root, &mut data, work);
                    }
                    Err(problem) if work.replanned => {
                        let text = format!("Stopped: the plan of {} cannot be used, {problem}.", t.agent);
                        return self.finish(root, TaskState::Failed, &text);
                    }
                    Err(problem) => {
                        work.replanned = true;
                        Some(problem)
                    }
                }
            }
        };
        self.ask_for_plan(root, &mut work, problem.as_deref())?;
        self.save_work(root, &mut data, work)
    }

    // ---- git --------------------------------------------------------------------------

    /// Each part, and the shared branch, has at most one job at a time.
    fn git(&mut self, root: &Task, part: Option<&str>, job: GitJob) {
        self.effects
            .retain(|e| !matches!(e, Effect::Git { root: r, part: p, .. } if *r == root.id && p.as_deref() == part));
        self.effects.push(Effect::Git { root: root.id.clone(), part: part.map(str::to_owned), job: Box::new(job) });
    }

    fn create_job(&self, root: &Task, branch: String, base: Option<String>) -> Result<GitJob> {
        let project = self.env.cfg.projects.get(&root.project).context("the project is no longer configured")?;
        let parent = self.env.cfg.service.state_dir.join("worktrees").join(&root.project);
        Ok(GitJob::Create { project: project.path.clone(), parent, branch, base })
    }

    fn prepare_branch(&mut self, root: &Task) -> Result<()> {
        let job = self.create_job(root, format!("team/{}", short(&root.id)), None)?;
        self.git(root, None, job);
        Ok(())
    }

    /// What Git has to do for a part in its present step, if anything.
    fn part_job(&self, root: &Task, work: &Work, part: &Part) -> Result<Option<GitJob>> {
        let title = if part.title.is_empty() { &root.description } else { &part.title };
        let (author, subject) = (part.agent.clone(), title.replace('\n', " "));
        Ok(match (part.step, &work.tree, &part.tree) {
            (Step::Preparing, Some(shared), _) => {
                let branch = format!("{}-{}", shared.branch, part.id);
                Some(self.create_job(root, branch, Some(shared.branch.clone()))?)
            }
            (Step::Committing, _, Some(tree)) => Some(GitJob::Commit { tree: tree.clone(), author, subject }),
            (Step::Merging, Some(shared), Some(tree)) => {
                Some(GitJob::Merge { shared: shared.clone(), part: tree.clone(), author, subject })
            }
            _ => None,
        })
    }

    pub fn git_done(&mut self, root_id: &str, part: Option<&str>, result: Result<Done, String>) -> Result<()> {
        let Some(root) = self.running(root_id)? else { return Ok(()) };
        let mut data = root_data(&root)?;
        let Some(mut work) = data.work.take() else { return Ok(()) };
        match part {
            None => {
                if work.stage != Stage::Preparing {
                    return Ok(());
                }
                let tree = match result {
                    Ok(Done::Created(tree)) => tree,
                    Ok(_) => return Ok(()),
                    Err(e) => {
                        return self.finish(&root, TaskState::Failed, &format!("Cannot prepare the worktree: {e}"));
                    }
                };
                let dirty = if tree.owner_had_changes { " Your uncommitted changes are not included." } else { "" };
                let text = format!(
                    "Work starts on branch {}, from {}.{dirty} To add something, reply to one of its messages; \
                     everything else you write goes to the main agents.",
                    tree.branch,
                    short(&tree.base)
                );
                self.notice(&root.conversation_id, Some(&root.id), text)?;
                work.tree = Some(tree);
                work.stage = Stage::Running;
            }
            Some(id) => self.part_job_done(&root, &mut work, id, result)?,
        }
        self.advance(&root, data, work)
    }

    fn part_job_done(&self, root: &Task, work: &mut Work, id: &str, result: Result<Done, String>) -> Result<()> {
        let alone = work.is_single();
        let Some(part) = work.part_mut(id) else { return Ok(()) };
        let aside = |text: String| self.aside(&root.conversation_id, Some(&root.id), text);
        match (part.step, result) {
            (Step::Preparing, Ok(Done::Created(tree))) => {
                part.tree = Some(tree);
                part.step = Step::Working;
                let part = part.clone();
                self.start_helper(root, work, &part, None)
            }
            (Step::Committing, Ok(Done::Committed(commit))) => self.part_committed(root, part, alone, commit),
            (Step::Committing, Err(e)) if (1..=MAX_CONFLICTS).contains(&part.conflicts) => {
                part.conflicts += 1;
                part.step = Step::Working;
                self.ask_helper(root, part, format!("Your result cannot be committed yet: {e}. Finish the merge."))
            }
            (Step::Merging, Ok(Done::Merged)) => {
                part.step = Step::Done;
                let text = format!("Part {} is done ({}): {}", part.id, part.agent, part.title);
                self.notice(&root.conversation_id, Some(&root.id), text)
            }
            (Step::Merging, Ok(Done::Conflict(files))) if part.conflicts < MAX_CONFLICTS => {
                part.conflicts += 1;
                part.step = Step::Working;
                aside(format!("Part {} conflicts with the others in {}.", part.id, files.join(", ")))?;
                let body = format!(
                    "Meanwhile other parts were finished, and they changed the same places. Git has started to merge \
                     them into this folder. Solve the conflicts in these files so that both changes keep working, \
                     remove the markers, and run the tests again:\n{}",
                    files.join("\n")
                );
                self.ask_helper(root, part, body)
            }
            (Step::Merging, Ok(Done::Conflict(files))) => {
                fail(part, &format!("still conflicts with the other parts in {}", files.join(", ")));
                Ok(())
            }
            (Step::Preparing | Step::Committing | Step::Merging, Err(e)) => {
                fail(part, &format!("Git could not go on: {e}"));
                let text = format!("Part {} failed: {}", part.id, part.report);
                self.notice(&root.conversation_id, Some(&root.id), text)
            }
            _ => Ok(()), // the result of a job that was repeated
        }
    }

    fn part_committed(&self, root: &Task, part: &mut Part, alone: bool, commit: Commit) -> Result<()> {
        let Some(tree) = &part.tree else { return Ok(()) };
        let next = if part.direct { Step::Done } else { Step::Ready };
        part.stat = commit.stat;
        // After a conflict the final check looks at the result.
        let Some(head) = commit.head.filter(|_| part.conflicts == 0 && !part.reviewers.is_empty()) else {
            part.step = next;
            return Ok(());
        };
        part.step = Step::Reviewing;
        part.reviews.clear();
        let change = format!("{}, {}..{}\n{}", tree.branch, short(&tree.base), short(&head), part.stat);
        let what = if alone { "the change".to_owned() } else { format!("part {} ({})", part.id, part.title) };
        let text = format!("Review of {what} by {}. Branch {change}", part.reviewers.join(", "));
        self.aside(&root.conversation_id, Some(&root.id), text)?;
        let mut body = format!("Review {what}, written by {}.\n", part.agent);
        if !alone {
            body.push_str(&format!("\nThe task was:\n{}\n", part.task));
        }
        body.push_str(&format!("\nBranch {change}\n\nSee it with: git diff {}..{head}", tree.base));
        self.ask_review(root, part, &part.reviewers, body)
    }

    // ---- helpers at work ----------------------------------------------------------------

    /// Start what can start, merge what is finished, and end when all is done.
    fn advance(&mut self, root: &Task, mut data: RootData, mut work: Work) -> Result<()> {
        if work.stage == Stage::Running {
            loop {
                work.drop_orphans();
                let merging = work.parts.iter().any(|p| p.step == Step::Merging);
                if !merging && let Some(part) = work.parts.iter_mut().find(|p| p.step == Step::Ready) {
                    // One after the other: each has to fit what is there already.
                    part.step = Step::Merging;
                    let id = part.id.clone();
                    self.start_job(root, &work, &id)?;
                }
                let start = work.startable(&self.helpers_elsewhere(root)?);
                if start.is_empty() {
                    break;
                }
                for id in start {
                    self.start_part(root, &mut work, &id)?;
                }
            }
            if work.parts.iter().all(Part::is_settled) {
                return self.conclude_work(root, &work);
            }
        }
        self.save_work(root, &mut data, work)
    }

    fn start_job(&mut self, root: &Task, work: &Work, id: &str) -> Result<()> {
        let Some(part) = work.part(id) else { return Ok(()) };
        if let Some(job) = self.part_job(root, work, part)? {
            self.git(root, Some(id), job);
        }
        Ok(())
    }

    fn start_part(&mut self, root: &Task, work: &mut Work, id: &str) -> Result<()> {
        let shared = work.tree.clone();
        let Some(part) = work.part_mut(id) else { return Ok(()) };
        let before = part.tried.last().filter(|_| part.tree.is_some()).cloned();
        if part.direct && part.tree.is_none() {
            part.tree = shared;
        }
        if part.tree.is_none() {
            part.step = Step::Preparing;
            return self.start_job(root, work, id);
        }
        part.step = Step::Working;
        let part = part.clone();
        self.start_helper(root, work, &part, before.as_deref())
    }

    /// Agents whose helper is busy with other work in the same project.
    fn helpers_elsewhere(&self, root: &Task) -> Result<BTreeSet<String>> {
        let mut busy = BTreeSet::new();
        for other in store::running_roots(self.c, None)? {
            if other.id != root.id
                && other.project == root.project
                && let Some(work) = root_data(&other)?.work
            {
                busy.extend(work.active_agents().map(str::to_owned));
            }
        }
        Ok(busy)
    }

    /// Start parts that waited for a helper which worked for another task, and
    /// pass on those whose helper has nothing to do or to wait for any more.
    pub(super) fn advance_waiting(&mut self) -> Result<()> {
        for root in store::running_roots(self.c, None)?.into_iter().filter(|r| r.mode == Mode::Implement) {
            let mut data = root_data(&root)?;
            let Some(work) = data.work.take().filter(|w| w.stage == Stage::Running) else { continue };
            let mut lost = None;
            for (i, part) in work.parts.iter().enumerate().filter(|(_, p)| p.step == Step::Working) {
                if store::open_for_helper(self.c, &root.id, &part.subject(), &part.agent)? == 0 {
                    lost = Some(i);
                }
            }
            if let Some(i) = lost {
                self.give_up(&root, data, work, i, "stopped without a result")?;
                continue;
            }
            if !work.startable(&self.helpers_elsewhere(&root)?).is_empty() {
                self.advance(&root, data, work)?;
            }
        }
        Ok(())
    }

    /// `before` is an agent that had to give the part up.
    fn start_helper(&self, root: &Task, work: &Work, part: &Part, before: Option<&str>) -> Result<()> {
        let mut body = String::new();
        if let Some(before) = before {
            body.push_str(&format!(
                "{before} had to give this up. Its unfinished work is in this folder: look at `git status`, `git diff` \
                 and the last commits, keep what is good, and finish it.\n\n"
            ));
        }
        if part.id == FINAL {
            body.push_str("All parts are in this folder now. Check that they work together.\n");
            for p in work.parts.iter().filter(|p| p.id != FINAL) {
                let end = if p.step == Step::Done { "done" } else { "NOT finished" };
                body.push_str(&format!(
                    "\n--- Part {} by {}, {end}: {}\n{}\n",
                    p.id,
                    p.agent,
                    p.title,
                    clip(&p.report, 1_500)
                ));
                if !p.open.is_empty() {
                    body.push_str(&format!("Open after the review: {}\n", clip(&p.open, 1_500)));
                }
            }
            return self.ask_helper(root, part, body);
        }
        if !work.is_single() {
            body.push_str(&format!("Your part is {}: {}\n\n", part.id, part.title));
        }
        body.push_str(&part.task);
        let others = |step: fn(&Part) -> bool| {
            let others = work.parts.iter().filter(|p| p.id != part.id && p.id != FINAL && step(p));
            others.map(|p| format!("\n- {} by {}: {}", p.id, p.agent, p.title)).collect::<String>()
        };
        for (title, parts) in [
            ("Finished before, and in this folder already", others(|p| p.step == Step::Done)),
            ("Other parts, which are not yours", others(|p| !p.is_settled())),
        ] {
            if !parts.is_empty() {
                body.push_str(&format!("\n\n{title}:{parts}"));
            }
        }
        if !part.open.is_empty() {
            body.push_str(&format!("\n\nThe last review found:\n{}", part.open));
        }
        self.ask_helper(root, part, body)
    }

    fn ask_helper(&self, root: &Task, part: &Part, body: String) -> Result<()> {
        // A part that is the whole request is the owner's own text.
        let sender = if body == root.description { OWNER } else { COORDINATOR };
        let m = Message::new(&root.conversation_id, sender, Kind::Implement, body)
            .root(&root.id)
            .about(Some(part.subject()))
            .to(&[&part.agent]);
        self.ask_agents(&m, std::slice::from_ref(&part.agent))
    }

    fn ask_review(&self, root: &Task, part: &Part, reviewers: &[String], body: String) -> Result<()> {
        let m = Message::new(&root.conversation_id, COORDINATOR, Kind::ReviewRequest, body)
            .root(&root.id)
            .about(Some(part.subject()))
            .to(reviewers);
        self.ask_agents(&m, reviewers)
    }

    /// A helper finished a turn: with its part, or with a question.
    pub(super) fn helper_turn(&mut self, root: &Task, id: &str, t: &TurnInfo, reply: Reply) -> Result<()> {
        let mut data = root_data(root)?;
        let Some(mut work) = data.work.take() else { return Ok(()) };
        let for_owner = work.is_single() || id == FINAL;
        let Some(part) = work.part_mut(id).filter(|p| p.step == Step::Working && p.agent == t.agent) else {
            return Ok(());
        };
        let subject = part.subject();
        let text = if reply.text.is_empty() { "(no reply)" } else { &reply.text };
        // What is meant for the owner is part of the chat; the rest is only of
        // interest to those who work on this part.
        let result = for_owner && reply.actions.iter().all(|a| matches!(a, Action::Remember { .. }));
        let said = Message::new(&root.conversation_id, &t.agent, Kind::Answer, text)
            .root(&root.id)
            .parent(t.trigger())
            .about((!result).then(|| subject.clone()));
        self.post(&said, Room::Inner)?;
        let mut unheard = false;
        for action in reply.actions {
            match action {
                Action::SendMessage { .. } | Action::Broadcast { .. } => {
                    unheard |= !self.question(root, t, action)?;
                }
                Action::Remember { .. } => {}
                _ => {
                    self.refuse(root, &t.label(), "a helper can only ask questions.")?;
                }
            }
        }
        if store::open_for_helper(self.c, &root.id, &subject, &t.agent)? > 0 {
            return Ok(()); // goes on when the answers are there
        }
        if unheard && !part.unheard {
            // It wanted to know something, so it is hardly finished.
            part.unheard = true;
            let body = "Your message reached nobody: you can only ask the other main agents, not the owner, and the \
                        same text only once. Decide yourself what you can decide, finish the part, and say what you \
                        decided.";
            self.ask_helper(root, part, body.to_owned())?;
            return self.save_work(root, &mut data, work);
        }
        if for_owner {
            store::move_post(self.c, &said.id, Room::Main)?;
        }
        part.report = text.to_owned();
        if part.write {
            part.step = Step::Committing;
            self.start_job(root, &work, id)?;
        } else {
            part.step = Step::Done;
        }
        self.advance(root, data, work)
    }

    /// A helper could not finish its turn. It goes on once after a restart;
    /// otherwise another agent takes over its folder.
    pub(super) fn helper_failed(
        &mut self,
        root: &Task,
        id: &str,
        t: &TurnInfo,
        reason: &str,
        state: DeliveryState,
    ) -> Result<()> {
        if state == DeliveryState::Cancelled {
            // By `/stop`, which ends the whole task next. If not, the part is
            // found by `advance_waiting`.
            return Ok(());
        }
        let mut data = root_data(root)?;
        let Some(mut work) = data.work.take() else { return Ok(()) };
        let Some(i) = work.parts.iter().position(|p| p.id == id && p.agent == t.agent && p.step == Step::Working)
        else {
            return Ok(());
        };
        if state == DeliveryState::Interrupted && !work.parts[i].resumed {
            work.parts[i].resumed = true;
            let body = "The service was restarted while you worked on your part. What you did is still in this folder. \
                        Look at `git status` and `git diff` first, do not repeat what is done, and finish the part.";
            self.ask_helper(root, &work.parts[i], body.to_owned())?;
            return self.save_work(root, &mut data, work);
        }
        self.give_up(root, data, work, i, reason)
    }

    /// Hand the part to an agent that has not tried it yet.
    fn give_up(&mut self, root: &Task, data: RootData, mut work: Work, i: usize, reason: &str) -> Result<()> {
        let part = &work.parts[i];
        let (id, before) = (part.id.clone(), part.agent.clone());
        store::cancel_helper(self.c, &root.id, &part.subject())?;
        let mut tried = part.tried.clone();
        tried.push(before.clone());
        let able = |a: &String| {
            self.env.available.contains(a) && !tried.contains(a) && (!part.write || self.can_write(&root.project, a))
        };
        let next = work.agents.iter().find(|a| able(a)).cloned();
        let reviewer = next.as_ref().and_then(|n| work.reviewer(n, &tried).or_else(|| work.reviewer(n, &[])));
        let part = &mut work.parts[i];
        part.tried = tried;
        match next {
            Some(next) => {
                let text = format!("{next} takes over part {id} from {before}.");
                self.notice(&root.conversation_id, Some(&root.id), text)?;
                if part.reviewers.contains(&next) {
                    part.reviewers = reviewer.into_iter().collect();
                }
                part.agent = next;
                part.step = Step::Waiting;
            }
            None => fail(part, &format!("{before} {reason}")),
        }
        self.advance(root, data, work)
    }

    pub(super) fn review_turn(&mut self, root: &Task, id: &str, t: &TurnInfo, reply: Option<Reply>) -> Result<()> {
        let mut data = root_data(root)?;
        let Some(mut work) = data.work.take() else { return Ok(()) };
        let alone = work.is_single();
        let Some(i) = work.parts.iter().position(|p| p.id == id && p.step == Step::Reviewing) else { return Ok(()) };

        let mut verdict = None;
        if let Some(reply) = &reply {
            for action in &reply.actions {
                if let Action::Review { verdict: v, comments } = action {
                    let detail = if comments.trim().is_empty() { &reply.text } else { comments };
                    verdict = Some((*v, clip(detail, 4_000)));
                }
            }
            let label = match &verdict {
                Some((Verdict::Approve, _)) => "approved",
                Some((Verdict::Changes, _)) => "changes needed",
                None => "no verdict",
            };
            let shown = match &verdict {
                Some((_, detail)) if reply.text.is_empty() => detail,
                _ => &reply.text,
            };
            let review =
                Message::new(&root.conversation_id, &t.agent, Kind::Review, format!("Review: {label}\n{shown}"));
            self.post(&review.root(&root.id).about(Some(work.parts[i].subject())), Room::Inner)?;
        } else if !alone {
            // It could not look at it at all, so somebody else does.
            let part = &work.parts[i];
            let asked: Vec<String> = part.reviewers.iter().chain(part.reviews.keys()).cloned().collect();
            if let Some(next) = work.reviewer(&part.agent, &asked) {
                let part = &mut work.parts[i];
                part.reviews.insert(t.agent.clone(), None);
                part.reviewers = vec![next];
                self.ask_review(root, part, &part.reviewers, t.trigger().body.clone())?;
                return self.save_work(root, &mut data, work);
            }
        }

        let limit = self.env.cfg.limits.review_rounds;
        let part = &mut work.parts[i];
        part.reviews.insert(t.agent.clone(), verdict);
        if part.reviewers.iter().any(|r| !part.reviews.contains_key(r)) {
            return self.save_work(root, &mut data, work);
        }
        let findings: Vec<String> = part
            .reviews
            .iter()
            .filter_map(|(who, v)| match v {
                Some((Verdict::Changes, text)) => Some(format!("{who}: {text}")),
                _ => None,
            })
            .collect();
        let reviewed = part.reviewers.iter().all(|r| part.reviews.get(r).is_some_and(Option::is_some));
        part.open = match (findings.is_empty(), reviewed) {
            (false, _) => findings.join("\n\n"),
            (true, false) => format!("No verdict from {}.", list(&part.reviewers)),
            (true, true) => String::new(),
        };
        if !findings.is_empty() && part.round < limit {
            part.round += 1;
            part.step = Step::Working;
            let body =
                format!("The review found problems. Fix what is right and explain what is not.\n\n{}", part.open);
            self.ask_helper(root, part, body)?;
        } else {
            part.step = if part.direct { Step::Done } else { Step::Ready };
        }
        self.advance(root, data, work)
    }

    // ---- the end --------------------------------------------------------------------------

    fn conclude_work(&self, root: &Task, work: &Work) -> Result<()> {
        let failed = work.parts.iter().any(|p| p.step == Step::Failed);
        let open: String = work
            .parts
            .iter()
            .filter(|p| !p.open.is_empty())
            .map(|p| format!("\nOpen after the review of part {}: {}", p.id, clip(&p.open, 600)))
            .collect();
        let last = work.parts.last().context("work without parts")?;
        let mut text = match work.is_single() {
            true => match (failed, last.open.is_empty(), last.reviewers.is_empty()) {
                (true, ..) => format!("Stopped: {}", last.report),
                (_, false, _) => "Finished, but not approved.".to_owned(),
                (_, _, true) => "Done, not reviewed.".to_owned(),
                _ => format!("Done and approved by {}.", last.reviewers.join(", ")),
            },
            false if failed => format!("Finished with gaps:\n{}", work.board()),
            false => format!("All {} parts are done.", work.parts.len() - 1),
        };
        text.push_str(&open);
        let tree = work.tree.as_ref().context("work without a branch")?;
        if last.stat.is_empty() && !failed {
            text.push_str("\nNo files were changed.");
        } else {
            let stat = if last.stat.is_empty() { String::new() } else { format!("\n{}", last.stat) };
            text.push_str(&format!("\nBranch {}.{stat}\n{}", tree.branch, merge_hint(tree)));
        }
        let state = if failed || !open.is_empty() { TaskState::Failed } else { TaskState::Completed };
        self.finish(root, state, &text)
    }

    /// Pick up after a restart. Git jobs can be repeated; a helper whose turn
    /// was lost goes through [`Self::helper_failed`].
    pub(super) fn resume_work(&mut self, root: &Task) -> Result<()> {
        let mut data = root_data(root)?;
        let Some(work) = data.work.take() else { return Ok(()) };
        if work.stage == Stage::Preparing {
            self.prepare_branch(root)?;
        }
        for part in &work.parts {
            self.start_job(root, &work, &part.id)?;
        }
        self.advance(root, data, work)
    }

    /// What is being worked on in this conversation, for the main agents.
    pub(super) fn board(&self, conversation: &str) -> Result<String> {
        let mut text = String::new();
        for root in store::running_roots(self.c, Some(conversation))? {
            if let Some(work) = root_data(&root)?.work {
                text.push_str(&format!("{}\n{}\n", clip(&root.description, 300), work.board()));
            }
        }
        Ok(text)
    }
}

fn fail(part: &mut Part, why: &str) {
    part.step = Step::Failed;
    part.report = why.to_owned();
    if let Some(tree) = part.tree.as_ref().filter(|_| !part.direct) {
        part.report.push_str(&format!(" (what there is: branch {}, folder {})", tree.branch, tree.path.display()));
    }
}

/// The plan as the owner sees it.
fn plan_text(work: &Work) -> String {
    let line = |p: &Part| {
        let after = match p.after.is_empty() || p.id == FINAL {
            true => String::new(),
            false => format!(", after {}", p.after.join(" and ")),
        };
        let review =
            if p.reviewers.is_empty() { String::new() } else { format!(", review {}", p.reviewers.join(", ")) };
        if p.id == FINAL {
            format!("Then {} checks the whole.", p.agent)
        } else {
            format!("{}. {}: {}{after}{review}", p.id, p.agent, p.title)
        }
    };
    work.parts.iter().map(line).collect::<Vec<_>>().join("\n")
}

fn merge_hint(tree: &Worktree) -> String {
    format!("Nothing was merged into your branch or pushed. To merge it yourself: git merge {}", tree.branch)
}
