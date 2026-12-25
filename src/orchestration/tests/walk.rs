//! Jobs that go through whatever can happen, in any order. Two things have to
//! hold: no job ever waits for something that nobody will bring, and from every
//! place good agents and an owner who answers can bring it to its end.

use super::*;
use crate::domain::evidence::Audit;
use crate::orchestration::prompts;
use crate::policy;
use crate::storage::jobs::Topic;
use crate::storage::records::Approval;

/// Repeatable chance (xorshift).
struct Chance(u64);

impl Chance {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap()
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn of<'a, T>(&mut self, all: &'a [T]) -> &'a T {
        &all[self.below(all.len())]
    }
}

const JOBS: [&str; 9] = [
    "Fix it",
    "Fix it",
    "/new --quick Fix it",
    "/new --quick Fix it",
    "/new --council Fix it",
    "/new --council Fix it",
    "/new --research Why?",
    "/new --supervised Fix it",
    "/new --supervised Fix it",
];

const WORDS: [&str; 18] = [
    "/pause",
    "/resume",
    "/resume",
    "/retry",
    "/retry",
    "/retry",
    "/lead codex",
    "/lead claude",
    "/mode quick",
    "/mode full",
    "/mode council",
    "/mode supervised",
    "/audit",
    "Use the other table",
    "Why?",
    "@opencode Is that safe?",
    "@codex Is that safe?",
    "/status",
];

impl World {
    fn begin_turns(&mut self) {
        for start in self.engine(|e| e.candidates()).0 {
            if self.running.iter().any(|(s, _)| s.key == start.key) {
                continue;
            }
            if let Some(prepared) = self.engine(|e| e.prepare(&start)).0 {
                self.running.push((start, prepared));
            }
        }
        let writers = self.running.iter().filter(|(s, _)| s.access == Access::Write).count();
        assert!(writers <= 1, "two write at once");
    }

    /// As many statuses as the plan has criteria.
    fn coverage(&self, task: &Task, status: &'static str) -> Vec<&'static str> {
        let job = self.load(task.job);
        let criteria = self.engine(|e| e.criteria(&job)).0;
        vec![status; criteria.len()]
    }

    /// The ids of the findings an audit has to settle.
    fn open_findings(&self, task: &Task) -> Vec<String> {
        let job = self.load(task.job);
        let ledger = self.engine(|e| e.ledger(&job)).0;
        ledger.into_iter().filter(|e| e.is_open()).map(|e| e.id).collect()
    }

    fn settled(&self, task: &Task, disposition: &'static str, major: &[&str], status: &'static str) -> String {
        let ids = self.open_findings(task);
        let earlier: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), disposition)).collect();
        audit_with(&task.revision, &self.coverage(task, status), major, &earlier)
    }

    fn good_reply(&self, task: &Task) -> String {
        match prompts::wanted(&self.load(task.job), task) {
            Some("plan") => plan("Do it"),
            Some("research") => research(),
            Some("review") => review(&task.revision, &[]),
            Some("audit") => self.settled(task, "fixed", &[], "verified"),
            Some("pr_text") => block("pr_text", json!({ "title": "Fix it", "body": "Why" })),
            _ => "Done.".into(),
        }
    }

    fn end_a_turn(&mut self, chance: &mut Chance, is_good: bool) {
        if self.running.is_empty() {
            return;
        }
        let at = chance.below(self.running.len());
        let task = tasks::load(&self.c, self.running[at].0.task).unwrap();
        let good = self.good_reply(&task);
        if is_good {
            return self.finish(task.id, Ok(good));
        }
        let call = |tool: &str, arguments: Value| {
            format!("So.\n\n```clawmesh\n{}\n```", json!([{ "tool": tool, "arguments": arguments }]))
        };
        let fails = |kind| {
            let error = TurnError::new(kind, "no");
            Err(if matches!(kind, ErrorKind::Crashed) { error.sent() } else { error })
        };
        let result = match chance.below(14) {
            0..=5 => Ok(good),
            6 => Ok("I do not know.".into()),
            7 if task.role == Role::CodeReviewer || task.role == Role::PlanReviewer => {
                Ok(review(&task.revision, &[&format!("a race {}", chance.below(3))]))
            }
            7 if task.role == Role::QualityAuditor => {
                let status = *chance.of(&["gap", "not_run", "verified"]);
                let disposition = *chance.of(&["still_open", "fixed", "invalid"]);
                Ok(self.settled(&task, disposition, &[&format!("a race {}", chance.below(3))], status))
            }
            7 => fails(ErrorKind::Crashed),
            8 => fails(ErrorKind::Crashed),
            9 => fails(ErrorKind::Auth),
            10 => Err(TurnError::new(ErrorKind::Auth, "no").sent()),
            11 => Ok(call("propose_transition", json!({ "to": "plan", "reason": "It is wrong" }))),
            12 => Ok(call("request_approval", json!({ "question": "Which one?", "options": ["old", "new"] }))),
            _ => {
                let (role, access) = *chance.of(&[("advisor", "read_only"), ("implementer", "write")]);
                let words = format!("Look at {}", chance.below(100));
                let target = *chance.of(&["codex", "opencode"]);
                Ok(call(
                    "delegate_task",
                    json!({ "target": target, "role": role, "access": access, "instructions": words }),
                ))
            }
        };
        self.running.remove(at);
        let traces = if chance.one_in(15) && task.access == Access::ReadOnly { vec!["a.rs".into()] } else { vec![] };
        self.engine(|e| e.turn_ended(task.id, now_ms(), result, &traces));
    }

    /// Read from what is stored, not from the engine: a supervised job has a
    /// passing audit of exactly its current evidence, and nothing against it.
    fn assert_audited(&self, job: &Job, what: &str) {
        if job.mode != Mode::Supervised {
            return;
        }
        let subject = self.engine(|e| e.quality_subject(job)).0.expect("a commit");
        let audits = records::artifacts(&self.c, job.id, records::QUALITY_AUDIT).unwrap();
        let of_it: Vec<Audit> = audits.iter().filter(|a| a.subject == subject).map(|a| a.parse().unwrap()).collect();
        assert!(
            !of_it.is_empty() && of_it.iter().all(Audit::passes),
            "{what} without a passing audit of {subject}\n{}",
            self.story(job.id)
        );
    }

    fn end_actions(&mut self, chance: &mut Chance, is_good: bool) {
        for order in self.orders() {
            let job = self.load(order.job);
            if matches!(order.action, Action::OpenPr { .. } | Action::Merge { .. }) {
                self.assert_audited(&job, "published");
            }
            let head = job.visible_sha().unwrap_or_default().to_owned();
            if let Action::Merge { sha } = &order.action {
                let sql =
                    "SELECT count(*) FROM approvals WHERE gate = 'merge' AND state = 'approved' AND target LIKE ?1";
                let approved: i64 = self.c.query_row(sql, [format!("%{sha}%")], |r| r.get(0)).unwrap();
                assert!(approved > 0 && head == *sha, "merged without an approval for this commit");
            }
            if is_good || chance.one_in(2) {
                let done = self.well(&order);
                self.end(&order, Ok(done));
                continue;
            }
            let result = match (&order.action, chance.below(4)) {
                (_, 0) => Err("no"),
                (Action::Commit { .. }, _) => Ok(Done::Commit(Commit { head, stat: String::new(), files: vec![] })),
                (Action::Inspect { .. }, _) => Ok(Done::Remains(Remains { head, files: vec!["M a.rs".into()] })),
                (Action::Checks { sha }, 1) => Ok(Done::Checks(vec![check(sha, "error")])),
                (Action::Checks { sha }, _) => Ok(Done::Checks(vec![check(sha, "failed")])),
                (Action::PollCi { .. }, 1) => Ok(Done::Ci(Ci::Pending("it runs".into()))),
                (Action::PollCi { .. }, 2) => Ok(Done::Ci(Ci::Stuck("a conflict".into()))),
                (Action::PollCi { .. }, _) => Ok(Done::Ci(Ci::Failed("CI failed: build".into()))),
                (Action::Merge { .. }, _) => Ok(Done::Ci(Ci::Pending("not yet".into()))),
                _ => Ok(self.well(&order)),
            };
            self.end(&order, result);
        }
    }

    fn open_questions(&self, job: JobId) -> Vec<Approval> {
        records::pending(&self.c, job).unwrap()
    }

    fn answer_one(&mut self, chance: &mut Chance, job: JobId, is_good: bool) {
        let open = self.open_questions(job);
        if open.is_empty() {
            return;
        }
        let approval = chance.of(&open);
        let choice = match approval.gate {
            Gate::Decision => "0",
            _ if is_good => YES,
            // Ending it is boring, so it is rare.
            gate => match policy::choices(gate)[chance.below(policy::choices(gate).len())].0 {
                CANCEL | ENOUGH if !chance.one_in(8) => YES,
                choice => choice,
            },
        };
        self.tap_button(&policy::button(&approval.id, choice));
    }

    /// What happened, for a walk that failed.
    fn story(&self, job: JobId) -> String {
        let mut events =
            self.c.prepare("SELECT kind || ' ' || detail FROM events WHERE job = ?1 ORDER BY seq").unwrap();
        let events: Vec<String> = events.query_map([job], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        let tasks: Vec<String> = tasks::of_job(&self.c, job)
            .unwrap()
            .iter()
            .map(|t| format!("{} {} {:?} {:?} of {:?}: {:?}", t.id, t.who(), t.access, t.state, t.parent, t.error))
            .collect();
        format!("{}\n{}", events.join("\n"), tasks.join("\n"))
    }

    fn time_passes(&self) {
        self.c.execute("UPDATE actions SET not_before_ms = 0", []).unwrap();
        self.c.execute("UPDATE tasks SET not_before_ms = 0", []).unwrap();
    }

    /// What Telegram does with a wish for a topic.
    fn give_topic(&mut self, chance: &mut Chance, id: JobId, is_good: bool) {
        if self.load(id).thread_id.is_some() || self.load(id).topic != Topic::Pending {
            return;
        }
        match chance.below(if is_good { 1 } else { 4 }) {
            0 | 1 => {
                let thread = 1_000 + i32::try_from(chance.below(1_000_000)).unwrap();
                self.engine(|e| e.topic_created(id, thread));
            }
            2 => drop(self.engine(|e| e.topic_unknown(id))),
            _ => drop(self.engine(|e| e.topic_refused(id, "no"))),
        }
    }

    /// Write in the topic, or in General if there is none.
    fn write_to(&mut self, id: JobId, words: &str) {
        let effects = match self.load(id).thread_id {
            Some(thread) => self.write(Some(thread), words),
            None if words.starts_with('/') => self.write(None, &format!("{words} {id}")),
            None => return,
        };
        for effect in effects {
            if let Effect::StopTurn(task) = effect {
                self.finish(task, Err(TurnError::new(ErrorKind::Cancelled, "").sent()));
            }
        }
    }

    /// Somebody has to have the next move.
    fn check_that_it_can_go_on(&mut self, id: JobId, way: &[String]) {
        self.begin_turns();
        let job = self.load(id);
        let runs = !self.running.is_empty() || !records::open_actions(&self.c, id).unwrap().is_empty();
        let pauses: i64 = self
            .c
            .query_row("SELECT count(*) FROM tasks WHERE state = 'queued' AND not_before_ms > ?1", [now_ms()], |r| {
                r.get(0)
            })
            .unwrap();
        let asked = self.open_questions(id).iter().any(|a| a.gate != Gate::Reopen);
        let good = match job.state {
            _ if job.thread_id.is_none() => true, // it said what to do
            JobState::CreatingTopic => false,
            JobState::Queued | JobState::Running => runs || pauses > 0 || asked,
            JobState::WaitingApproval => asked,
            JobState::Cancelling => runs,
            JobState::Paused | JobState::Blocked => true, // it said what to do
            JobState::Cancelled | JobState::Failed | JobState::Done => !runs,
        };
        let open: Vec<String> =
            tasks::open(&self.c, id).unwrap().iter().map(|t| format!("{} {} {:?}", t.id, t.who(), t.state)).collect();
        assert!(
            good,
            "nobody has the next move: {:?} at {:?}\ntasks: {open:?}\nway: {way:#?}\n{}",
            job.state,
            job.stage,
            self.story(id)
        );
        assert!(!self.said("internal error"), "{way:#?}\n{:#?}", self.posts());
    }

    fn bring_to_its_end(&mut self, chance: &mut Chance, id: JobId, way: &[String]) {
        for _ in 0..300 {
            let job = self.load(id);
            match job.state {
                JobState::Done if job.outcome == Some(Outcome::LocalComplete) => {
                    return self.assert_audited(&job, "ended");
                }
                JobState::Done | JobState::Cancelled => return,
                _ if job.thread_id.is_none() => {
                    self.write_to(id, "/retry");
                    self.give_topic(chance, id, true);
                }
                JobState::Paused => self.write_to(id, "/resume"),
                JobState::Blocked if job.replan.as_deref() == Some("") || job.rework.as_deref() == Some("") => {
                    self.write_to(id, "Make it smaller");
                }
                JobState::Blocked => self.write_to(id, "/retry"),
                _ => {}
            }
            self.env.health.forget_trouble();
            self.time_passes();
            self.begin_turns();
            self.end_a_turn(chance, true);
            self.end_actions(chance, true);
            self.answer_one(chance, id, true);
        }
        let job = self.load(id);
        panic!(
            "it never ends: {:?} at {:?}, {:?}\nway: {way:#?}\n{}",
            job.state,
            job.stage,
            job.reason,
            self.story(id)
        );
    }
}

#[test]
fn every_job_can_go_on_and_reach_its_end() {
    let walks: u64 = std::env::var("WALKS").ok().and_then(|n| n.parse().ok()).unwrap_or(40);
    let mut ends = std::collections::BTreeMap::new();
    let first: u64 = std::env::var("FIRST").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    for seed in first..first + walks {
        let mut chance = Chance(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut w = World::new(if seed % 3 == 0 { LOCAL } else { FULL });
        let job = w.job(chance.of(&JOBS));
        let mut way = vec![format!("seed {seed}")];
        for _ in 0..60 {
            let before = w.load(job.id);
            if before.state.is_final() {
                break;
            }
            let what = match chance.below(20) {
                0..=6 => {
                    w.end_a_turn(&mut chance, false);
                    "a turn ends".to_owned()
                }
                7..=11 => {
                    w.end_actions(&mut chance, false);
                    "actions end".into()
                }
                12..=14 => {
                    w.answer_one(&mut chance, job.id, false);
                    "an answer".into()
                }
                15 | 16 => {
                    let words = if chance.one_in(40) { "/cancel" } else { *chance.of(&WORDS) };
                    w.write_to(job.id, words);
                    words.into()
                }
                17 => {
                    w.time_passes();
                    w.env.health.forget_trouble();
                    "time passes".into()
                }
                18 if chance.one_in(4) && before.thread_id.is_some() => {
                    w.engine(|e| e.topic_lost(job.id, -1, "deleted"));
                    "the topic is gone".into()
                }
                18 if before.thread_id.is_none() => {
                    w.give_topic(&mut chance, job.id, false);
                    "Telegram creates a topic, or not".into()
                }
                18 if chance.one_in(3) => {
                    w.c.execute("UPDATE approvals SET expires_ms = 1", []).unwrap();
                    w.engine(|e| e.expire_old());
                    "questions expire".into()
                }
                19 if chance.one_in(2) => {
                    w.running.clear();
                    w.engine(|e| e.recover());
                    "a restart".into()
                }
                _ => continue,
            };
            let after = w.load(job.id);
            way.push(format!("{what}: {:?} at {:?}", after.state, after.stage));
            w.check_that_it_can_go_on(job.id, &way);
        }
        w.bring_to_its_end(&mut chance, job.id, &way);
        let outcome = w.load(job.id).outcome.map_or("cancelled", Outcome::as_str);
        *ends.entry(outcome).or_insert(0) += 1;
    }
    // The walks are worth something only if they get far.
    assert!(ends.get("merged").is_some_and(|n| *n * 4 > walks), "{ends:?}");
}
