//! The reports room: every few hours, what happened since the last report.

use anyhow::Result;

use super::{Flow, RootData, TurnInfo, root_data};
use crate::actions::Reply;
use crate::config::Reports;
use crate::model::{COORDINATOR, Kind, Mode, Room, TaskState, clip, new_id, now_ms};
use crate::prompt;
use crate::scheduler::{Cron, show};
use crate::store::{self, Message, Task};

/// When the next report is due, and what the last one covered.
const NEXT: &str = "report_next_ms";
const SEEN: &str = "report_seen";
const SINCE: &str = "report_since_ms";

/// What a report is made of.
struct Facts {
    /// Complete in itself, in case nobody writes it up.
    plain: String,
    said: Vec<Message>,
}

impl Flow<'_> {
    /// Write a report if its time has come. Times missed while the service was
    /// down or paused are made up for once.
    pub(super) fn run_reports(&mut self, now: i64) -> Result<()> {
        let Some(reports) = &self.env.cfg.telegram.reports else { return Ok(()) };
        let tz = self.env.cfg.service.time_zone()?;
        let due = self.number(NEXT)?;
        if due.is_some_and(|at| now < at) {
            return Ok(());
        }
        // Also when the schedule was changed: the next time is then too far off
        // at most once.
        let Some(next) = Cron::parse(&reports.schedule)?.next(now, &tz) else { return Ok(()) };
        store::set_setting(self.c, NEXT, &next.to_string())?;
        if due.is_none() {
            return self.covered(now); // the first start: nothing happened before
        }
        self.report_to(reports, now).map(|_| ())
    }

    /// `/report`: returns what to answer in the chat it was asked in.
    pub(super) fn report_now(&mut self) -> Result<String> {
        const NOTHING: &str = "Nothing happened since the last report.";
        let now = now_ms();
        if let Some(reports) = &self.env.cfg.telegram.reports {
            return Ok(if self.report_to(reports, now)? { "It comes in the reports room." } else { NOTHING }.into());
        }
        let facts = self.facts("", now)?;
        self.covered(now)?;
        Ok(facts.map_or_else(|| NOTHING.into(), |f| f.plain))
    }

    /// Returns false if there is nothing to report.
    fn report_to(&mut self, reports: &Reports, now: i64) -> Result<bool> {
        let conv = self.open_conversation(reports.chat_id, reports.topic_id)?;
        let Some(facts) = self.facts(&conv.id, now)? else { return Ok(false) };
        self.covered(now)?;
        let writer = reports.agent.clone().filter(|a| self.env.available.contains(a));
        let root = Task {
            id: new_id(),
            root_id: String::new(),
            parent_id: None,
            conversation_id: conv.id.clone(),
            project: conv.project.clone(),
            mode: Mode::Direct,
            creator: COORDINATOR.into(),
            assignee: writer.clone(),
            state: TaskState::Running,
            description: "Write the report.".into(),
            max_turns: 1,
            turns_used: 0,
            deadline_ms: now_ms() + self.env.cfg.limits.max_minutes * 60_000,
            data: serde_json::to_value(RootData { report: Some(facts.plain.clone()), ..RootData::default() })?,
        };
        let root = Task { root_id: root.id.clone(), ..root };
        store::insert_task(self.c, &root)?;
        let Some(writer) = writer else {
            self.close_report(&root, COORDINATOR, &facts.plain)?;
            return Ok(true);
        };
        let body = format!("{}\n\nWhat was said:\n{}", facts.plain, prompt::transcript(&facts.said, 16_000));
        let m = Message::new(&conv.id, COORDINATOR, Kind::ReportRequest, body).root(&root.id).to(&[&writer]);
        self.ask_agents(&m, &[writer])?;
        Ok(true)
    }

    /// The writer is done. If it failed, the plain list has to do.
    pub(super) fn report_turn(&mut self, root: &Task, t: &TurnInfo, reply: Option<&Reply>) -> Result<()> {
        match reply.map(|r| r.text.as_str()).filter(|text| !text.is_empty()) {
            Some(text) => self.close_report(root, &t.agent, text),
            None => {
                let plain = root_data(root)?.report.unwrap_or_default();
                self.close_report(root, COORDINATOR, &plain)
            }
        }
    }

    pub(super) fn close_report(&self, root: &Task, sender: &str, text: &str) -> Result<()> {
        self.post(&Message::new(&root.conversation_id, sender, Kind::Report, text).root(&root.id), Room::Main)?;
        store::finish_root(self.c, &root.id, TaskState::Completed, "")?;
        Ok(())
    }

    fn number(&self, key: &str) -> Result<Option<i64>> {
        Ok(store::setting(self.c, key)?.and_then(|v| v.parse().ok()))
    }

    /// The next report starts here.
    fn covered(&self, now: i64) -> Result<()> {
        store::set_setting(self.c, SEEN, &store::last_seq(self.c)?.to_string())?;
        store::set_setting(self.c, SINCE, &now.to_string())
    }

    /// Everything since the last report, except the reports themselves.
    fn facts(&self, reports: &str, now: i64) -> Result<Option<Facts>> {
        let since = self.number(SINCE)?.unwrap_or(now - 4 * 3_600_000);
        let said = store::said_since(self.c, self.number(SEEN)?.unwrap_or(0), reports, 60)?;
        let tasks = store::roots_since(self.c, since, reports)?;
        if tasks.is_empty() || said.is_empty() && tasks.iter().all(|t| t.state == TaskState::Running) {
            return Ok(None);
        }
        let tz = self.env.cfg.service.time_zone()?;
        let mut plain = format!("Since {}:", show(since, &tz));
        for (title, state) in [
            ("Done", TaskState::Completed),
            ("Needs you", TaskState::Failed),
            ("Still running", TaskState::Running),
            ("Stopped by you", TaskState::Cancelled),
        ] {
            let tasks: Vec<&Task> = tasks.iter().filter(|t| t.state == state).collect();
            if tasks.is_empty() {
                continue;
            }
            plain.push_str(&format!("\n\n{title}"));
            for task in tasks {
                plain.push_str(&format!("\n• {}: {}", task.project, clip(&one_line(&task.description), 160)));
                let end = store::result(self.c, &task.id)?;
                if !end.is_empty() {
                    plain.push_str(&format!("\n  {}", clip(&one_line(&end), 240)));
                } else if let Some(work) = root_data(task)?.work {
                    plain.push_str(&format!("\n  {}", work.board().replace('\n', "\n  ")));
                }
            }
        }
        Ok(Some(Facts { plain, said }))
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
