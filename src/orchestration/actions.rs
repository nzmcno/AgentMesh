//! Things done outside the database: Git, checks, GitHub. Each is written down
//! before it starts, with its exact target, and first looks at what is already
//! there, so that it can be done again after a crash.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

use super::{Engine, prompts};
use crate::config::{Config, Project};
use crate::domain::evidence::{Plan, Report};
use crate::domain::workflow;
use crate::domain::{
    Access, ActionId, ActionState, Completion, Gate, JobId, JobState, Stage, TaskId, TaskState, clip, new_id, now_ms,
    short,
};
use crate::policy;
use crate::storage::jobs::{self, Job};
use crate::storage::records::{self, CheckRun};
use crate::storage::tasks::{self, Task};
use crate::verification::checks;
use crate::verification::github::{Ci, Found, GitHub, Pr};
use crate::workspace::{self, Commit, Folders, Remains};

/// Talking to GitHub again after this, doubled each time.
const REMOTE_PAUSE_MS: i64 = 5_000;
const REMOTE_ATTEMPTS: i64 = 4;
const CI_PAUSE_MS: i64 = 30_000;
/// No CI has even started by then.
const CI_ABSENT_MS: i64 = 10 * 60_000;
const CI_LIMIT_MS: i64 = 24 * 3_600_000;
/// GitHub shows a pushed commit in the pull request by then.
const CI_FOREIGN_MS: i64 = 2 * 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Action {
    /// Make the branch and the folders of the job.
    Workspace,
    /// Show this commit to readers.
    View {
        sha: String,
    },
    /// Commit what a writer left.
    Commit {
        task: TaskId,
    },
    /// Look at what a writer left that did not end properly. `again`: its
    /// trouble may have passed.
    Inspect {
        task: TaskId,
        again: bool,
    },
    /// Throw that away, as the owner said.
    Discard {
        task: TaskId,
    },
    Checks {
        sha: String,
    },
    OpenPr {
        sha: String,
    },
    PollCi {
        since_ms: i64,
    },
    Merge {
        sha: String,
    },
    /// See how a push or a merge ended, for a job that nobody wants any more.
    LookUp,
}

impl Action {
    pub fn task(&self) -> Option<TaskId> {
        match self {
            Action::Commit { task } | Action::Inspect { task, .. } | Action::Discard { task } => Some(*task),
            _ => None,
        }
    }

    /// Nobody may write in the folder of the job meanwhile.
    pub fn needs_work_folder(&self) -> bool {
        self.task().is_some() || matches!(self, Action::Workspace)
    }

    /// A step of the workflow that is only taken while the job is running.
    fn is_step(&self) -> bool {
        matches!(self, Action::Checks { .. } | Action::OpenPr { .. } | Action::PollCi { .. } | Action::Merge { .. })
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Action::PollCi { .. }) || self.publishes()
    }

    /// Others see what it does, so its end has to be known. Looking it up
    /// counts as well.
    pub fn publishes(&self) -> bool {
        matches!(self, Action::OpenPr { .. } | Action::Merge { .. } | Action::LookUp)
    }

    fn describe(&self) -> &'static str {
        match self {
            Action::Workspace => "the branch and folder of the job could not be made",
            Action::View { .. } => "the commit could not be shown to readers",
            Action::Commit { .. } => "the work could not be committed",
            Action::Inspect { .. } => "the folder could not be inspected",
            Action::Discard { .. } => "the changes could not be discarded",
            Action::Checks { .. } => "the checks could not be run",
            Action::OpenPr { .. } => "the pull request could not be opened",
            Action::PollCi { .. } => "the pull request could not be looked at",
            Action::Merge { .. } => "the merge did not work",
            Action::LookUp => "the pull request could not be looked up",
        }
    }
}

/// An action with everything it needs, so that it can run on its own.
#[derive(Debug)]
pub struct Order {
    pub id: ActionId,
    pub job: JobId,
    pub action: Action,
    folders: Folders,
    project: Option<Project>,
    branch: String,
    base: String,
    /// The last commit we know of.
    head: String,
    /// Author and subject of a commit, or title and text of a pull request.
    words: (String, String),
    pr: i64,
    output: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Local Git commands; worktrees of a project share one repository.
    Git,
    /// Tests may need the whole machine. They can be stopped at any time.
    Checks,
    Remote,
}

#[derive(Debug, Clone)]
pub enum Done {
    /// The commit the job starts from, if it has a project.
    Workspace(Option<String>),
    View,
    Commit(Commit),
    Remains(Remains),
    Discarded,
    Checks(Vec<CheckRun>),
    Pr(Pr),
    Ci(Ci),
    Found(Option<Found>),
}

impl Order {
    /// Which of the things that only one action may do at a time it does.
    pub fn lane(&self) -> Lane {
        match self.action {
            Action::Checks { .. } => Lane::Checks,
            Action::OpenPr { .. } | Action::PollCi { .. } | Action::Merge { .. } | Action::LookUp => Lane::Remote,
            _ => Lane::Git,
        }
    }

    /// `git` is for actions that need the repository only for a moment; those of
    /// [`Lane::Git`] run while the caller holds it.
    pub async fn run(&self, cfg: &Arc<Config>, git: &Mutex<()>) -> Result<Done> {
        let (work, branch) = (&self.folders.work, self.branch.as_str());
        let project = || self.project.as_ref().context("the project is not configured any more");
        let github = || GitHub::new(cfg, project()?);
        Ok(match &self.action {
            Action::Workspace => self.make_folders(cfg).await?,
            Action::View { sha } => {
                workspace::show(&project()?.path, &self.folders.view, sha).await?;
                Done::View
            }
            Action::Commit { .. } => {
                let (author, subject) = &self.words;
                let project = project()?;
                let found = workspace::agent_files(&project.path, work, &self.base).await?;
                ensure!(
                    project.allow_agent_files || found.is_empty(),
                    "it changes files with which the programs of agents can be made to run things: {}. An agent has \
                     to undo that, or you set allow_agent_files = true for this project",
                    clip(&found.join(", "), 500)
                );
                Done::Commit(workspace::commit(&project.path, work, branch, &self.base, author, subject).await?)
            }
            Action::Inspect { .. } => Done::Remains(workspace::remains(&project()?.path, work).await?),
            Action::Discard { .. } => {
                workspace::discard(&project()?.path, work, branch, &self.head).await?;
                Done::Discarded
            }
            Action::Checks { sha } => {
                let (folder, groups) = (&self.folders.check, cfg.groups());
                {
                    let _alone = git.lock().await;
                    workspace::show(&project()?.path, folder, sha).await?;
                }
                let runs = checks::run(project()?, folder, &self.base, sha, &self.output, &groups).await;
                // What was built there can be large, and the next run starts anew.
                let _alone = git.lock().await;
                if let Err(e) = workspace::forget(&project()?.path, folder).await {
                    tracing::warn!(job = %self.job, error = format!("{e:#}"), "the folder of the checks stays");
                }
                Done::Checks(runs?)
            }
            Action::OpenPr { sha } => {
                let (title, body) = &self.words;
                Done::Pr(github()?.open(branch, sha, title, body).await?)
            }
            Action::PollCi { .. } => Done::Ci(github()?.status(self.pr, &self.head).await?),
            Action::Merge { sha } => Done::Ci(github()?.merge(self.pr, sha).await?),
            Action::LookUp => Done::Found(github()?.look_up(branch, self.pr).await?),
        })
    }

    async fn make_folders(&self, cfg: &Config) -> Result<Done> {
        let Some(project) = &self.project else {
            tokio::fs::create_dir_all(&self.folders.scratch).await?;
            return Ok(Done::Workspace(None));
        };
        let base = match self.base.as_str() {
            "" if project.completion == Completion::LocalOnly => {
                workspace::base_commit(&project.path, &project.base_branch).await?
            }
            "" => GitHub::new(cfg, project)?.newest_base().await?,
            known => known.to_owned(),
        };
        workspace::create(&project.path, &self.folders.work, &self.branch, &base).await?;
        workspace::show(&project.path, &self.folders.view, &base).await?;
        Ok(Done::Workspace(Some(base)))
    }
}

impl Engine<'_> {
    pub(super) fn intend(&self, job: &Job, action: &Action, pause_ms: i64) -> Result<()> {
        let target = serde_json::to_string(action)?;
        records::intend(self.c, job.id, &target, pause_ms)?;
        self.note(job, "intends", &target)
    }

    pub(super) fn intend_once(&self, job: &Job, action: &Action) -> Result<()> {
        let same = |a: &Action| std::mem::discriminant(a) == std::mem::discriminant(action);
        if self.open_actions(job)?.iter().any(same) { Ok(()) } else { self.intend(job, action, 0) }
    }

    pub(super) fn open_actions(&self, job: &Job) -> Result<Vec<Action>> {
        let rows = records::open_actions(self.c, job.id)?;
        rows.iter().map(|row| Ok(serde_json::from_str(&row.target)?)).collect()
    }

    /// Withdraw steps of the workflow that have not started.
    pub(super) fn drop_actions(&self, job: &Job) -> Result<()> {
        for row in records::open_actions(self.c, job.id)?.iter().filter(|row| row.state == ActionState::Queued) {
            // One that nobody can read would stop the job forever.
            if serde_json::from_str::<Action>(&row.target).map_or(true, |action| action.is_step()) {
                records::action_ended(self.c, row.id, false, "withdrawn")?;
            }
        }
        Ok(())
    }

    /// Whether the owner has not said yet what happens to this task's files.
    pub(super) fn is_interrupted(&self, job: &Job, task: TaskId) -> Result<bool> {
        let mut open = records::pending(self.c, job.id)?.into_iter();
        Ok(open.any(|a| a.gate == Gate::Interrupted && a.target["task"].as_i64() == Some(task.0)))
    }

    /// Actions whose time has come. From here on they count as running.
    pub fn orders(&mut self) -> Result<Vec<Order>> {
        let mut out = vec![];
        for row in records::due_actions(self.c, now_ms())? {
            out.extend(self.apart(row.job, Some(row.id), |e| e.order_of(&row))?.flatten());
        }
        Ok(out)
    }

    /// `None` if its time has not come, or is over.
    fn order_of(&mut self, row: &records::Action) -> Result<Option<Order>> {
        let mut job = jobs::load(self.c, row.job)?;
        let action: Action = serde_json::from_str(&row.target)?;
        if action.is_step() && (job.state != JobState::Running || job.thread_id.is_none()) {
            return Ok(None); // it waits for /resume or for a topic
        }
        // Looked at again at the last moment: an approval may have run out.
        let facts = self.facts(&job)?;
        let stands = match &action {
            Action::OpenPr { sha } => {
                job.head_sha.as_ref() == Some(sha)
                    && facts.push_approved
                    && facts.code_review == workflow::Reviewed::Passed
                    && facts.checks == workflow::Checked::Passed
                    && workflow::quality_ok(&facts)
            }
            Action::Merge { sha } => job.head_sha.as_ref() == Some(sha) && workflow::go(&facts),
            _ => true,
        };
        if !stands {
            records::action_ended(self.c, row.id, false, "its conditions do not hold any more")?;
            self.note(&job, "withdrawn", &row.target)?;
            job.stage = if job.stage == Stage::Merge { Stage::Ci } else { Stage::Test };
            self.save(&mut job)?;
            self.advance(&mut job)?;
            return Ok(None);
        }
        records::action_started(self.c, row.id)?;
        self.order(&job, row.id, action).map(Some)
    }

    fn order(&self, job: &Job, id: ActionId, action: Action) -> Result<Order> {
        let dir = self.cfg().storage.workspace_dir.join(job.id.to_string());
        let words = match &action {
            Action::Commit { task } => {
                let task = tasks::load(self.c, *task)?;
                (task.agent.label().to_owned(), commit_subject(job, &task))
            }
            Action::OpenPr { .. } => self.pr_text(job)?,
            _ => Default::default(),
        };
        Ok(Order {
            id,
            job: job.id,
            action,
            folders: Folders::of(&dir),
            project: self.project(job).cloned(),
            branch: job.branch(),
            base: job.base_sha.clone().unwrap_or_default(),
            head: job.visible_sha().unwrap_or_default().to_owned(),
            words,
            pr: job.pr_number.unwrap_or_default(),
            output: self.cfg().storage.artifact_dir.join(job.id.to_string()),
        })
    }

    /// An action is over, with a result or with an error.
    pub fn action_ended(&mut self, order: &Order, result: Result<Done, String>) -> Result<()> {
        let mut job = jobs::load(self.c, order.job)?;
        let text = match &result {
            Ok(done) => clip(&format!("{done:?}"), 2_000),
            Err(e) => clip(e, 2_000),
        };
        let row = records::open_actions(self.c, job.id)?.into_iter().find(|a| a.id == order.id);
        let attempts = row.map_or(0, |a| a.attempts);
        let is_wanted = !job.state.is_final() && job.state != JobState::Cancelling;
        let most = match order.action {
            Action::LookUp => 2,
            _ if is_wanted && order.action.is_remote() => REMOTE_ATTEMPTS,
            _ => 0,
        };
        if result.is_err() && attempts < most {
            // The answer may have been lost, not the work. It looks again first.
            records::action_again(self.c, order.id, REMOTE_PAUSE_MS << attempts, &text)?;
            return self.note(&job, "action_again", &text);
        }
        records::action_ended(self.c, order.id, result.is_ok(), &text)?;
        self.note(&job, "action", &format!("{}: {text}", serde_json::to_string(&order.action)?))?;
        if !is_wanted {
            self.remember(&mut job, &order.action, result)?;
            return self.settle_cancel(&mut job);
        }
        match result {
            Ok(done) => self.take_result(&mut job, &order.action, done)?,
            Err(e) => {
                let task = order.action.task().map(|id| tasks::load(self.c, id)).transpose()?;
                if let Some(task) = task.filter(|t| !t.state.is_over()) {
                    // Its files are still there. They are looked at again when
                    // the job goes on, and whoever goes on is told why.
                    let why = task.error.is_none().then(|| format!("could not hand in its work: {e}"));
                    tasks::set_state(self.c, task.id, TaskState::Waiting, why.as_deref())?;
                }
                self.block(&mut job, &format!("{}: {e}", order.action.describe()))?;
            }
        }
        self.heed(&mut job)?;
        self.advance(&mut job)
    }

    /// What became true although nobody wants the job any more.
    fn remember(&mut self, job: &mut Job, action: &Action, result: Result<Done, String>) -> Result<()> {
        let merged = match result {
            Ok(Done::Commit(commit)) => {
                if Some(commit.head.as_str()) != job.visible_sha() {
                    job.head_sha = Some(commit.head);
                }
                job.left_by = None;
                None
            }
            Ok(Done::Discarded) => {
                job.left_by = None;
                None
            }
            Ok(Done::Pr(pr)) => {
                (job.pr_number, job.pr_url) = (Some(pr.number), Some(pr.url));
                None
            }
            Ok(Done::Ci(Ci::Merged(sha))) => Some(sha),
            Ok(Done::Found(Some(found))) => {
                (job.pr_number, job.pr_url) = (Some(found.pr.number), Some(found.pr.url));
                found.merged
            }
            Err(_) if *action == Action::LookUp => {
                let place = job.pr_url.clone().unwrap_or_else(|| format!("branch {}", job.branch()));
                let text = format!("GitHub did not say how the last push or merge ended. Look there yourself: {place}");
                return self.say(job, &text);
            }
            // The answer may have been lost, not the work.
            Err(_) if action.publishes() => return self.intend(job, &Action::LookUp, 0),
            _ => return Ok(()),
        };
        if let Some(sha) = merged {
            self.say(job, &format!("The merge had already happened, as {}.", short(&sha)))?;
            job.merge_sha = Some(sha);
        }
        self.save(job)
    }

    fn take_result(&mut self, job: &mut Job, action: &Action, done: Done) -> Result<()> {
        match (action, done) {
            (_, Done::Workspace(base)) => {
                let dir = self.cfg().storage.workspace_dir.join(job.id.to_string());
                job.work_dir = Some(dir.to_string_lossy().into_owned());
                job.view_sha.clone_from(&base);
                job.base_sha = base;
                self.save(job)
            }
            (Action::View { sha }, Done::View) => {
                job.view_sha = Some(sha.clone());
                self.save(job)
            }
            (Action::Commit { task }, Done::Commit(commit)) => self.committed(job, *task, &commit),
            (Action::Inspect { task, again }, Done::Remains(remains)) => {
                let task = tasks::load(self.c, *task)?;
                self.inspected(job, &task, &remains, *again)
            }
            (Action::Discard { task }, Done::Discarded) => {
                self.say(job, "The unfinished changes are gone.")?;
                self.folder_is_clean(job)?;
                let task = tasks::load(self.c, *task)?;
                if task.state.is_over() {
                    return Ok(()); // they were in the way of somebody else
                }
                let why = task.error.clone().unwrap_or_else(|| "was interrupted".into());
                let same = self.env.health.is_ready(task.agent);
                self.again(job, &task, &why, same)
            }
            (_, Done::Checks(runs)) => self.checked_now(job, &runs),
            (Action::OpenPr { sha }, Done::Pr(pr)) => {
                job.pr_number = Some(pr.number);
                job.pr_url = Some(pr.url.clone());
                job.pushed_sha = Some(sha.clone());
                job.ci = None;
                self.save(job)?;
                self.say(job, &format!("Pull request {} shows {}: {}", pr.number, short(sha), pr.url))
            }
            (_, Done::Ci(ci)) => self.looked_at_pr(job, action, ci),
            (action, done) => anyhow::bail!("{action:?} ended with {done:?}"),
        }
    }

    /// Nothing is left that somebody has not committed.
    fn folder_is_clean(&self, job: &mut Job) -> Result<()> {
        job.left_by = None;
        self.save(job)
    }

    fn committed(&mut self, job: &mut Job, task: TaskId, commit: &Commit) -> Result<()> {
        let task = tasks::load(self.c, task)?;
        self.folder_is_clean(job)?;
        let has_changed = Some(commit.head.as_str()) != job.visible_sha();
        let said = match &task.report {
            Some(report @ Report::Work(_)) => super::calls::render_report(report),
            _ => task.reply.clone().unwrap_or_default(),
        };
        if has_changed {
            // Reviews and checks of the commit before do not count for this one.
            job.head_sha = Some(commit.head.clone());
            job.head_round = job.work_round;
            job.ci = None;
            self.save(job)?;
            let body = format!("{}\n\n{}", clip(&said, 2_000), commit.stat);
            self.keep(job, records::COMMIT, &commit.head, task.agent.as_str(), &body)?;
            let plan = self.current_plan(job)?.and_then(|p| p.parse::<Plan>().ok());
            let extra = plan.map(|p| p.unnamed(&commit.files).join("\n")).unwrap_or_default();
            if !extra.is_empty() {
                self.keep(job, records::EXTRA, &commit.head, "git", &clip(&extra, 1_000))?;
            }
            let run = self.project(job).map(|p| checks::run_by_checks(p, &commit.files).join("\n")).unwrap_or_default();
            if !run.is_empty() {
                self.keep(job, records::CHECK_FILES, &commit.head, "git", &clip(&run, 1_000))?;
            }
            let shown = format!("{}\n\nCommit {}\n{}", clip(&said, 2_000), short(&commit.head), commit.stat);
            self.speak(job, &task.who(), &shown)?;
        } else {
            self.speak(job, &task.who(), &format!("{}\n\n(no files changed)", clip(&said, 2_000)))?;
        }
        self.done(job, &task)?;
        let round = job.round();
        let more = tasks::open(self.c, job.id)?.iter().any(|t| t.revision == round && t.access == Access::Write);
        if more || job.head_round == job.work_round {
            return Ok(());
        }
        // The round is over and nothing is different.
        if job.stage == Stage::Repair
            && let Some(sha) = job.head_sha.clone()
            && self.facts(job)?.code_review == workflow::Reviewed::Blocking
        {
            job.head_round = job.work_round;
            job.stage = Stage::CodeReview;
            self.save(job)?;
            self.say(
                job,
                &format!(
                    "{} changed nothing, so the findings about {} are up to you.",
                    task.agent.label(),
                    short(&sha)
                ),
            )?;
            return self.ask(job, Gate::Review);
        }
        self.block(job, &format!("{} changed nothing", task.agent.label()))
    }

    fn inspected(&mut self, job: &mut Job, task: &Task, found: &Remains, again: bool) -> Result<()> {
        let why = task.error.clone().unwrap_or_else(|| "was interrupted".into());
        let expected = job.visible_sha().unwrap_or_default().to_owned();
        if found.files.is_empty() && found.head == expected {
            self.folder_is_clean(job)?;
            return if task.state.is_over() { Ok(()) } else { self.again(job, task, &why, again) };
        }
        let mut what = found.files.iter().take(20).map(|f| format!("- {f}")).collect::<Vec<_>>().join("\n");
        if found.files.len() > 20 {
            what.push_str(&format!("\n- and {} more", found.files.len() - 20));
        }
        if found.head != expected {
            what.push_str(&format!("\n- commit {} that the runtime did not make", short(&found.head)));
        }
        self.await_owner(job)?;
        let target = json!({ "task": task.id, "head": found.head, "files": found.files.len() });
        let text = format!(
            "{} {why}. It left unfinished changes on {}:\n{what}\n\nGo on from there, or discard them and start this \
             part again?",
            task.who(),
            job.branch()
        );
        self.question(job, Gate::Interrupted, &target, &text, policy::choices(Gate::Interrupted))?;
        Ok(())
    }

    /// Let a writer continue with the files as they are.
    pub(super) fn go_on(&mut self, job: &mut Job, task: &Task) -> Result<()> {
        let why = task.error.as_deref().unwrap_or("was interrupted");
        let body = format!(
            "There are changes in the folder that nobody has committed, and the owner wants to keep them. {} made them \
             and then stopped:\n{}\nLook at them first (git status, git diff), then go on.",
            task.agent.label(),
            prompts::data("the runtime", why)
        );
        if task.state.is_over() {
            // They belong to whoever writes next.
            let open = tasks::open(self.c, job.id)?;
            let Some(next) = open.iter().find(|t| t.access == Access::Write) else { return Ok(()) };
            job.left_by = Some(next.id);
            self.tell_task(next, tasks::CONTROLLER, &new_id(), &body)?;
            return Ok(());
        }
        let ready = self.writers(job);
        let Some(agent) = ready.iter().find(|a| **a == task.agent).or(ready.first()).copied() else {
            // It goes on waiting, and /retry comes back to it.
            return self.block(job, "no agent that may change files is available");
        };
        if agent != task.agent {
            tasks::reassign(self.c, task.id, agent, job.lead_epoch)?;
        }
        let task = tasks::load(self.c, task.id)?;
        self.tell_task(&task, tasks::CONTROLLER, &new_id(), &body)?;
        tasks::requeue(self.c, task.id, 0, None)
    }

    fn checked_now(&mut self, job: &mut Job, runs: &[CheckRun]) -> Result<()> {
        let mut lines = vec![];
        for run in runs {
            records::add_check(self.c, job.id, run)?;
            let mark = if run.passed() { "✅" } else { "❌" };
            let is_quiet = run.name == checks::CREDENTIALS && run.passed();
            if !is_quiet {
                lines.push(format!("{mark} {}", run.render()));
            }
        }
        let sha = job.head_sha.as_deref().map_or("", short);
        if lines.is_empty() {
            lines.push("This project has no required checks.".into());
        }
        self.say(job, &format!("Checks for {sha}:\n{}", lines.join("\n")))?;
        let broken: Vec<&CheckRun> = runs.iter().filter(|r| r.result == "error").collect();
        if let Some(run) = broken.first() {
            return self.block(job, &format!("check {} could not be started: {}", run.name, run.tail));
        }
        // Such a run would not count, and the checks would run again forever.
        if let Some(project) = self.project(job) {
            let required = |r: &&CheckRun| project.required_checks.contains(&r.name);
            if let Some(run) = runs.iter().filter(required).find(|r| !checks::is_current(project, r)) {
                return self.block(job, &format!("check {} did not run the configured command", run.name));
            }
        }
        Ok(())
    }

    fn looked_at_pr(&mut self, job: &mut Job, action: &Action, ci: Ci) -> Result<()> {
        let sha = job.pushed_sha.clone().unwrap_or_default();
        match ci {
            Ci::Merged(commit) => {
                if !matches!(action, Action::Merge { .. }) {
                    self.say(job, "The pull request was merged on GitHub.")?;
                    job.completion = Completion::ManualMerge;
                }
                job.ci = Some("passed".into());
                job.merge_sha = Some(commit);
                job.stage = Stage::Merge;
                self.save(job)
            }
            Ci::Passed(names) => {
                job.ci = Some("passed".into());
                self.save(job)?;
                self.keep(job, records::CI, &sha, "github", &names)?;
                self.say(job, &format!("CI is green for {}: {names}", short(&sha)))
            }
            Ci::Failed(why) => {
                job.ci = Some("failed".into());
                self.save(job)?;
                self.keep(job, records::CI, &sha, "github", &why)?;
                self.say(job, &format!("❌ {}", clip(&why, 1_500)))
            }
            Ci::Stuck(why) => self.block(job, &why),
            Ci::Pending(why) | Ci::Absent(why) | Ci::Foreign(why) if matches!(action, Action::Merge { .. }) => {
                // It was mergeable a moment ago, so somebody should look. /retry
                // starts again with the state on GitHub.
                job.ci = None;
                job.stage = Stage::Ci;
                self.block(job, &format!("GitHub does not merge it now: {why}"))
            }
            ci @ (Ci::Pending(_) | Ci::Absent(_) | Ci::Foreign(_)) => {
                let Action::PollCi { since_ms } = action else { return Ok(()) };
                let waited = now_ms() - since_ms;
                let (why, limit) = match ci {
                    Ci::Absent(why) => (format!("{why}. If this project has none, set allow_no_ci"), CI_ABSENT_MS),
                    Ci::Pending(why) => (why, CI_LIMIT_MS),
                    Ci::Foreign(why) if waited > CI_FOREIGN_MS => return self.block(job, &why),
                    Ci::Foreign(why) => (why, CI_LIMIT_MS),
                    _ => return Ok(()),
                };
                if waited > limit {
                    return self.block(job, &format!("waited {} min for GitHub: {why}", waited / 60_000));
                }
                self.intend(job, action, CI_PAUSE_MS)
            }
        }
    }
}

fn commit_subject(job: &Job, task: &Task) -> String {
    let verb = if task.stage == Stage::Repair { "Repair: " } else { "" };
    format!("{verb}{}", job.title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_survive_the_database() {
        for action in [
            Action::Workspace,
            Action::Inspect { task: TaskId(3), again: true },
            Action::Merge { sha: "abc".into() },
            Action::PollCi { since_ms: 5 },
        ] {
            let text = serde_json::to_string(&action).unwrap();
            assert_eq!(serde_json::from_str::<Action>(&text).unwrap(), action, "{text}");
        }
    }
}
