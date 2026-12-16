//! One piece of work that the agents share out: its parts, who does them, and
//! what waits for what. Pure state, no I/O; stored as JSON in the root task.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::actions::{PlannedPart, Verdict};
use crate::model::list;
use crate::workspace::Worktree;

/// Id of the part that checks the whole at the end.
pub const FINAL: &str = "final";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Every agent says how it would divide the work.
    Sharing,
    /// The lead writes the plan.
    Planning,
    /// Git makes the shared branch.
    Preparing,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Waiting,
    Preparing,
    Working,
    Committing,
    Reviewing,
    /// Only the merge is missing.
    Ready,
    Merging,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Part {
    pub id: String,
    /// Whose helper does it.
    pub agent: String,
    pub title: String,
    pub task: String,
    pub after: Vec<String>,
    pub reviewers: Vec<String>,
    /// Works on the shared branch itself, so nothing has to be merged.
    pub direct: bool,
    pub write: bool,
    pub step: Step,
    pub round: i64,
    /// How often its merge ended in conflicts.
    pub conflicts: u32,
    pub tree: Option<Worktree>,
    /// Finished reviews of this round; `None` is a review without a verdict.
    pub reviews: BTreeMap<String, Option<(Verdict, String)>>,
    /// What its helper said last, or why the part failed.
    pub report: String,
    /// Review findings that nobody fixed, or missing verdicts.
    pub open: String,
    /// Changed files, as Git lists them.
    pub stat: String,
    /// It was continued after a restart.
    pub resumed: bool,
    /// Its helper was told that a message of it reached nobody.
    pub unheard: bool,
    /// Agents that had to give it up.
    pub tried: Vec<String>,
}

impl Part {
    pub fn new(id: &str, agent: &str, title: &str, task: &str) -> Self {
        Self {
            id: id.into(),
            agent: agent.into(),
            title: title.into(),
            task: task.into(),
            after: vec![],
            reviewers: vec![],
            direct: true,
            write: true,
            step: Step::Waiting,
            round: 1,
            conflicts: 0,
            tree: None,
            reviews: BTreeMap::new(),
            report: String::new(),
            open: String::new(),
            stat: String::new(),
            resumed: false,
            unheard: false,
            tried: vec![],
        }
    }

    pub fn is_settled(&self) -> bool {
        matches!(self.step, Step::Done | Step::Failed)
    }

    /// Its agent's helper is taken, also while others review or merge.
    fn is_active(&self) -> bool {
        !self.is_settled() && self.step != Step::Waiting
    }

    /// How messages of this part are marked.
    pub fn subject(&self) -> String {
        format!("part {}", self.id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Work {
    /// Writes the plan and does the final check.
    pub lead: String,
    pub agents: Vec<String>,
    pub stage: Stage,
    /// How each agent would divide the work; `None` if it could not say.
    pub views: BTreeMap<String, Option<String>>,
    /// The plan was already sent back once.
    pub replanned: bool,
    pub tree: Option<Worktree>,
    pub parts: Vec<Part>,
}

impl Work {
    /// To be shared out among `agents`.
    pub fn shared(lead: &str, agents: Vec<String>) -> Self {
        let stage = Stage::Sharing;
        Self { lead: lead.into(), agents, stage, views: BTreeMap::new(), replanned: false, tree: None, parts: vec![] }
    }

    /// One agent does everything, others may review.
    pub fn single(writer: &str, reviewers: &[String], task: &str) -> Self {
        let mut part = Part::new("1", writer, "", task);
        part.reviewers = reviewers.to_vec();
        Self { stage: Stage::Preparing, parts: vec![part], ..Self::shared(writer, vec![writer.into()]) }
    }

    pub fn is_single(&self) -> bool {
        self.parts.len() == 1
    }

    pub fn part(&self, id: &str) -> Option<&Part> {
        self.parts.iter().find(|p| p.id == id)
    }

    pub fn part_mut(&mut self, id: &str) -> Option<&mut Part> {
        self.parts.iter_mut().find(|p| p.id == id)
    }

    /// Take over a plan, or say what is wrong with it. `writes` tells which
    /// agents may change files; the others can only look things up.
    pub fn plan(&mut self, planned: Vec<PlannedPart>, max: usize, writes: impl Fn(&str) -> bool) -> Result<(), String> {
        if planned.is_empty() || planned.len() > max {
            return Err(format!("it has {} parts, 1 to {max} are allowed", planned.len()));
        }
        let single = planned.len() == 1;
        let mut parts: Vec<Part> = vec![];
        for p in planned {
            let id = p.id.trim().to_lowercase();
            // The id becomes part of a branch name.
            if id.is_empty() || id.len() > 8 || !id.chars().all(|c| c.is_ascii_alphanumeric()) || id == FINAL {
                return Err(format!("{:?} is not a valid part id, use 1, 2, 3 …", p.id));
            }
            if parts.iter().any(|q| q.id == id) {
                return Err(format!("part {id} exists twice"));
            }
            let agent = p.agent.trim().trim_start_matches('@').to_lowercase();
            if !self.agents.contains(&agent) {
                return Err(format!("{agent:?} does not take part; choose from {}", self.agents.join(", ")));
            }
            let mut part = Part::new(&id, &agent, p.title.trim(), p.task.trim());
            part.after = p.after.iter().map(|a| a.trim().to_lowercase()).collect();
            part.write = writes(&agent);
            part.direct = single || !part.write;
            if part.write {
                part.reviewers = self.reviewer(&agent, &[]).into_iter().collect();
            }
            parts.push(part);
        }
        for p in &parts {
            if let Some(missing) = p.after.iter().find(|a| !parts.iter().any(|q| q.id == **a)) {
                return Err(format!("part {} waits for {missing:?}, which does not exist", p.id));
            }
        }
        let mut done: BTreeSet<&str> = BTreeSet::new();
        while let Some(p) =
            parts.iter().find(|p| !done.contains(p.id.as_str()) && p.after.iter().all(|a| done.contains(a.as_str())))
        {
            done.insert(&p.id);
        }
        if done.len() < parts.len() {
            return Err("some parts wait for each other".into());
        }

        if !single {
            let writer = [&self.lead].into_iter().chain(&self.agents).find(|a| writes(a));
            let agent = writer.unwrap_or(&self.lead);
            let mut last = Part::new(FINAL, agent, "final check", "");
            last.write = writer.is_some();
            last.after = parts.iter().map(|p| p.id.clone()).collect();
            parts.push(last);
        }
        self.parts = parts;
        self.stage = Stage::Preparing;
        Ok(())
    }

    /// The next agent after `author`, so that everybody reviews somebody.
    pub fn reviewer(&self, author: &str, not: &[String]) -> Option<String> {
        let at = self.agents.iter().position(|a| a == author).map_or(0, |i| i + 1);
        let mut round = self.agents.iter().cycle().skip(at).take(self.agents.len());
        round.find(|a| *a != author && !not.contains(a)).cloned()
    }

    pub fn active_agents(&self) -> impl Iterator<Item = &str> {
        self.parts.iter().filter(|p| p.is_active()).map(|p| p.agent.as_str())
    }

    /// Give up parts that wait for one that failed.
    pub fn drop_orphans(&mut self) {
        loop {
            let failed: Vec<String> =
                self.parts.iter().filter(|p| p.step == Step::Failed).map(|p| p.id.clone()).collect();
            let nothing_done = self.parts.iter().filter(|p| p.id != FINAL).all(|p| p.step == Step::Failed);
            let orphan = self.parts.iter_mut().filter(|p| p.step == Step::Waiting).find_map(|p| {
                let lost = p.after.iter().find(|a| failed.contains(a))?.clone();
                (p.id != FINAL || nothing_done).then_some((p, lost))
            });
            let Some((part, lost)) = orphan else { return };
            part.step = Step::Failed;
            part.report = format!("not started, because part {lost} did not finish");
        }
    }

    /// Parts that can start now. An agent has one helper at a time; `busy` are
    /// those whose helper works for another task in the same project.
    pub fn startable(&self, busy: &BTreeSet<String>) -> Vec<String> {
        let mut busy: BTreeSet<&str> = busy.iter().map(String::as_str).chain(self.active_agents()).collect();
        let ready = |p: &Part| {
            p.after.iter().filter_map(|id| self.part(id)).all(|q| match p.id == FINAL {
                true => q.is_settled(),
                false => q.step == Step::Done,
            })
        };
        let waiting = self.parts.iter().filter(|p| p.step == Step::Waiting && ready(p));
        waiting.filter(|p| busy.insert(&p.agent)).map(|p| p.id.clone()).collect()
    }

    /// One line for each part, for people.
    pub fn board(&self) -> String {
        match self.stage {
            Stage::Sharing => {
                let asked = self.agents.iter().filter(|a| !self.views.contains_key(*a)).cloned().collect::<Vec<_>>();
                return format!("being shared out, {} still to answer", list(&asked));
            }
            Stage::Planning => return format!("{} writes the plan", self.lead),
            Stage::Preparing => return "preparing the branch".into(),
            Stage::Running => {}
        }
        let line = |p: &Part| {
            let state = match p.step {
                Step::Waiting => {
                    let open = p.after.iter().filter(|id| self.part(id).is_some_and(|q| !q.is_settled()));
                    match open.cloned().collect::<Vec<_>>() {
                        open if open.is_empty() => format!("waits until the helper of {} is free", p.agent),
                        open => format!("waits for part {}", open.join(", ")),
                    }
                }
                Step::Preparing | Step::Working | Step::Committing => "in progress".into(),
                Step::Reviewing => format!("in review by {}", p.reviewers.join(", ")),
                Step::Ready | Step::Merging => "being merged".into(),
                Step::Done => "done".into(),
                Step::Failed => format!("failed: {}", p.report),
            };
            let title = if p.title.is_empty() { String::new() } else { format!(" {},", p.title) };
            format!("{}. {}:{title} {state}", p.id, p.agent)
        };
        self.parts.iter().map(line).collect::<Vec<_>>().join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(id: &str, agent: &str, after: &[&str]) -> PlannedPart {
        PlannedPart {
            id: id.into(),
            agent: agent.into(),
            title: format!("title {id}"),
            task: "do it".into(),
            after: after.iter().map(ToString::to_string).collect(),
        }
    }

    fn work() -> Work {
        Work::shared("claude", ["claude", "codex", "agy"].map(String::from).to_vec())
    }

    fn planned(parts: Vec<PlannedPart>) -> Work {
        let mut w = work();
        w.plan(parts, 6, |a| a != "agy").unwrap();
        w
    }

    fn set(w: &mut Work, id: &str, step: Step) {
        w.part_mut(id).unwrap().step = step;
    }

    #[test]
    fn parts_wait_for_each_other_and_for_a_free_helper() {
        let mut w = planned(vec![
            part("1", "@Codex", &[]),
            part("2", "claude", &["1"]),
            part("3", "codex", &[]),
            part("4", "agy", &[]),
        ]);
        let free = BTreeSet::new();
        assert_eq!(w.startable(&free), ["1", "4"], "3 has to wait for the helper of codex");
        assert_eq!(w.startable(&BTreeSet::from(["codex".into()])), ["4"], "busy with another task");
        set(&mut w, "1", Step::Reviewing);
        set(&mut w, "4", Step::Done);
        assert!(w.startable(&free).is_empty(), "a helper is taken until its part is merged");
        set(&mut w, "1", Step::Done);
        assert_eq!(w.startable(&free), ["2", "3"]);
        set(&mut w, "2", Step::Done);
        assert_eq!(w.startable(&free), ["3"]);
        set(&mut w, "3", Step::Failed);
        assert_eq!(w.startable(&free), [FINAL], "the final check runs also if a part failed");
    }

    #[test]
    fn who_cannot_write_gets_no_branch_and_everybody_else_a_reviewer() {
        let w = planned(vec![part("1", "codex", &[]), part("2", "agy", &[]), part("3", "claude", &[])]);
        let facts = |id: &str| {
            let p = w.part(id).unwrap();
            (p.agent.as_str(), p.write, p.direct, p.reviewers.join(","))
        };
        assert_eq!(facts("1"), ("codex", true, false, "agy".into()));
        assert_eq!(facts("2"), ("agy", false, true, String::new()));
        assert_eq!(facts("3"), ("claude", true, false, "codex".into()));
        assert_eq!(facts(FINAL), ("claude", true, true, String::new()));

        let w = planned(vec![part("1", "codex", &[])]);
        assert!(w.is_single() && w.parts[0].direct, "one part needs no second branch and no final check");
    }

    #[test]
    fn a_failed_part_takes_those_that_need_it_along() {
        let mut w = planned(vec![part("1", "codex", &[]), part("2", "claude", &["1"]), part("3", "codex", &["2"])]);
        set(&mut w, "1", Step::Failed);
        w.drop_orphans();
        assert!(w.parts.iter().all(|p| p.step == Step::Failed), "nothing is left to check:\n{}", w.board());
        assert!(w.part("3").unwrap().report.contains("part 2"));

        let mut w = planned(vec![part("1", "codex", &[]), part("2", "claude", &["1"]), part("3", "agy", &[])]);
        set(&mut w, "1", Step::Failed);
        w.drop_orphans();
        assert_eq!((w.part("2").unwrap().step, w.part("3").unwrap().step), (Step::Failed, Step::Waiting));
        assert_eq!(w.part(FINAL).unwrap().step, Step::Waiting);
    }

    #[test]
    fn impossible_plans_are_refused() {
        for (parts, why) in [
            (vec![], "0 parts"),
            ((0..7).map(|i| part(&i.to_string(), "codex", &[])).collect(), "7 parts"),
            (vec![part("1", "gpt", &[])], "does not take part"),
            (vec![part("1", "codex", &[]), part("1", "claude", &[])], "twice"),
            (vec![part("1", "codex", &["9"])], "does not exist"),
            (vec![part("1", "codex", &["1"])], "wait for each other"),
            (vec![part("1", "codex", &["2"]), part("2", "claude", &["1"])], "wait for each other"),
            (vec![part("../x", "codex", &[])], "valid part id"),
            (vec![part("final", "codex", &[])], "valid part id"),
        ] {
            let error = work().plan(parts, 6, |_| true).unwrap_err();
            assert!(error.contains(why), "{why}: {error}");
        }
    }

    proptest::proptest! {
        /// Whatever the plan and whatever fails, the work comes to an end.
        #[test]
        fn every_accepted_plan_ends(
            links in proptest::collection::vec((0usize..3, proptest::collection::vec(0usize..6, 0..3)), 1..7),
            fails in proptest::collection::vec(proptest::bool::ANY, 7),
        ) {
            let names = ["claude", "codex", "agy"];
            let plan = links.iter().enumerate().map(|(i, (who, after))| {
                let after: Vec<String> = after.iter().map(ToString::to_string).collect();
                PlannedPart { after, ..part(&i.to_string(), names[*who], &[]) }
            });
            let mut w = work();
            if w.plan(plan.collect(), 6, |a| a != "agy").is_ok() {
                for _ in 0..w.parts.len() {
                    w.drop_orphans();
                    for id in w.startable(&BTreeSet::new()) {
                        let i = w.parts.iter().position(|p| p.id == id).unwrap();
                        w.parts[i].step = if fails[i] { Step::Failed } else { Step::Done };
                    }
                }
                w.drop_orphans();
                proptest::prop_assert!(w.parts.iter().all(Part::is_settled), "{}", w.board());
            }
        }
    }
}
