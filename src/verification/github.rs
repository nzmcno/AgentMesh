//! Pull requests through the GitHub command line program. Every step looks
//! first at what is already there, so it can be repeated after a lost answer.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::agents::process::clean_env;
use crate::config::{self, Config, MergeMethod, Project};
use crate::domain::{clip, short};
use crate::redact::redact;
use crate::workspace::{self, REMOTE_ENV, Server};

const LIMIT: Duration = Duration::from_secs(120);
const FIELDS: &str = "number,url,state,headRefOid,headRefName,baseRefName,mergeable,mergeStateStatus,reviewDecision,\
                      statusCheckRollup,mergeCommit,isDraft";

/// This program adds no commit that nobody has reviewed and tested.
const YOURSELF: &str = "Solve that and merge it on GitHub yourself, then end this job with /cancel.";

/// One repository on GitHub, and the project it belongs to.
#[derive(Debug, Clone)]
pub struct GitHub {
    server: Server,
    repo: String,
    base: String,
    method: MergeMethod,
    required: Vec<String>,
    allow_no_ci: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub number: i64,
    pub url: String,
}

/// What is known of a pull request after a lost answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub pr: Pr,
    /// The commit that the merge made.
    pub merged: Option<String>,
}

/// The state of a pull request for one exact commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ci {
    /// Something still runs, or GitHub has not worked it out yet.
    Pending(String),
    /// A check that has to run, or any at all, has not started.
    Absent(String),
    /// It shows a commit that the job did not make.
    Foreign(String),
    /// The change has to be repaired.
    Failed(String),
    /// Nothing an agent could repair. The owner has to look.
    Stuck(String),
    Passed(String),
    /// Merged already, as this commit.
    Merged(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct View {
    number: i64,
    url: String,
    state: String,
    head_ref_oid: String,
    base_ref_name: String,
    #[serde(default)]
    mergeable: String,
    #[serde(default)]
    merge_state_status: String,
    #[serde(default)]
    review_decision: Option<String>,
    #[serde(default)]
    status_check_rollup: Option<Vec<Status>>,
    #[serde(default)]
    merge_commit: Option<Oid>,
    #[serde(default)]
    is_draft: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct Oid {
    oid: String,
}

/// A check run (`name`, `status`, `conclusion`) or a commit status (`context`,
/// `state`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Status {
    name: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    context: Option<String>,
    state: Option<String>,
    details_url: Option<String>,
    workflow_name: Option<String>,
    started_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Light {
    Green,
    Yellow,
    Red,
    /// It did not get as far as judging the change.
    Broken,
}

impl Status {
    fn name(&self) -> &str {
        self.name.as_deref().or(self.context.as_deref()).unwrap_or("(no name)")
    }

    fn light(&self) -> Light {
        if let Some(state) = self.state.as_deref() {
            return match state {
                "SUCCESS" => Light::Green,
                "PENDING" | "EXPECTED" => Light::Yellow,
                _ => Light::Red,
            };
        }
        if self.status.as_deref() != Some("COMPLETED") {
            return Light::Yellow;
        }
        match self.conclusion.as_deref() {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => Light::Green,
            Some("FAILURE" | "TIMED_OUT") => Light::Red,
            _ => Light::Broken,
        }
    }

    /// Whether this is the same check, started again after `old`. One that
    /// waits for its turn has no useful time yet.
    fn replaces(&self, old: &Self) -> bool {
        let is_same = (&self.name, &self.workflow_name) == (&old.name, &old.workflow_name);
        // Times of GitHub are written so that they sort like text.
        is_same && (self.light() == Light::Yellow || self.started_at > old.started_at)
    }
}

impl GitHub {
    pub fn new(cfg: &Config, project: &Project) -> Result<Self> {
        let name = &cfg.integration.github_cli;
        let server = Server {
            project: project.path.clone(),
            remote: project.remote.clone(),
            host: host(),
            gh: config::resolve_command(name).with_context(|| format!("{name} was not found"))?,
        };
        Ok(Self {
            server,
            repo: project.github.clone().context("the project has no github = \"owner/name\"")?,
            base: project.base_branch.clone(),
            method: project.merge_method,
            required: project.required_ci.clone(),
            allow_no_ci: project.allow_no_ci,
        })
    }

    /// Make sure that the remote is the repository that the owner is asked
    /// about, and no other place.
    pub async fn check_remote(&self) -> Result<()> {
        let Server { project, remote, host, .. } = &self.server;
        for url in workspace::remote_urls(project, remote).await? {
            ensure!(points_to(&url, host, &self.repo), "the remote {remote} is not {} on {host}", self.repo);
        }
        Ok(())
    }

    /// The commit new jobs start from: what is merged there, not what the owner
    /// has on this computer.
    pub async fn newest_base(&self) -> Result<String> {
        self.check_remote().await?;
        self.server.newest(&self.base).await
    }

    /// Whether the sign-in is good enough for the work. Changes nothing.
    /// Returns what the account may do with the repository.
    pub async fn check_access(&self) -> Result<String> {
        self.check_remote().await?;
        let view = self.run(&["repo", "view", &self.repo, "--json", "viewerPermission"], None).await?;
        let view: Value = serde_json::from_str(&view).context("gh gave an answer this version cannot read")?;
        let may = view["viewerPermission"].as_str().unwrap_or("nothing").to_owned();
        ensure!(["ADMIN", "MAINTAIN", "WRITE"].contains(&may.as_str()), "you may only {may} {}", self.repo);
        // Git signs in on its own, possibly as somebody else.
        let base = self.newest_base().await?;
        self.server.try_push(&base).await.context("git push would fail")?;
        Ok(may)
    }

    /// Push the commit and open a pull request for it, or find the one that is
    /// already there.
    pub async fn open(&self, branch: &str, sha: &str, title: &str, body: &str) -> Result<Pr> {
        self.check_remote().await?;
        self.server.push(branch, sha).await?;
        let pr = match self.find(branch).await? {
            Some(pr) => {
                // It was written for an earlier commit. Not worth stopping for.
                let args = ["pr", "edit", &pr.number.to_string(), "--title", title, "--body-file", "-"];
                if let Err(e) = self.gh(&args, Some(body)).await {
                    tracing::warn!(pr = pr.number, error = format!("{e:#}"), "the pull request keeps its old text");
                }
                pr
            }
            None => {
                let args =
                    ["pr", "create", "--head", branch, "--base", &self.base, "--title", title, "--body-file", "-"];
                // Whatever it answers, we look ourselves.
                let created = self.gh(&args, Some(body)).await;
                match self.find(branch).await? {
                    Some(pr) => pr,
                    None => bail!(created.err().unwrap_or_else(|| anyhow::anyhow!("the pull request was not created"))),
                }
            }
        };
        Ok(pr)
    }

    async fn find(&self, branch: &str) -> Result<Option<Pr>> {
        let fields = "number,url,isCrossRepository";
        let args = ["pr", "list", "--head", branch, "--base", &self.base, "--state", "open", "--json", fields];
        let found: Vec<Value> = serde_json::from_str(&self.gh(&args, None).await?)?;
        Ok(own_pr(&found))
    }

    /// See what is there, without changing anything. `number` is 0 as long as
    /// nobody knows of a pull request.
    pub async fn look_up(&self, branch: &str, number: i64) -> Result<Option<Found>> {
        if number == 0 {
            return Ok(self.find(branch).await?.map(|pr| Found { pr, merged: None }));
        }
        let view = self.view(number).await?;
        let merged = view.merge_commit.filter(|_| view.state == "MERGED").map(|commit| commit.oid);
        Ok(Some(Found { pr: Pr { number: view.number, url: view.url }, merged }))
    }

    async fn view(&self, number: i64) -> Result<View> {
        let text = self.gh(&["pr", "view", &number.to_string(), "--json", FIELDS], None).await?;
        serde_json::from_str(&text).context("gh gave an answer this version cannot read")
    }

    pub async fn status(&self, number: i64, sha: &str) -> Result<Ci> {
        let view = self.view(number).await?;
        let ci = self.judge(&view, sha);
        match ci {
            Ci::Failed(why) => Ok(Ci::Failed(format!("{why}{}", self.log(&view).await))),
            ci => Ok(ci),
        }
    }

    /// The end of the log of failed jobs, as far as GitHub Actions has one.
    async fn log(&self, view: &View) -> String {
        let failed = view.status_check_rollup.iter().flatten().filter(|s| s.light() == Light::Red);
        let mut text = String::new();
        let mut runs: Vec<&str> = failed.filter_map(|s| run_id(s.details_url.as_deref()?)).collect();
        runs.dedup();
        for run in runs.into_iter().take(2) {
            if let Ok(log) = self.gh(&["run", "view", run, "--log-failed"], None).await {
                let skip = log.chars().count().saturating_sub(2_500);
                text.push_str("\n\n");
                text.extend(log.chars().skip(skip));
            }
        }
        text
    }

    fn judge(&self, v: &View, sha: &str) -> Ci {
        let (number, url) = (v.number, &v.url);
        if v.state == "MERGED" {
            return match &v.merge_commit {
                Some(commit) if v.head_ref_oid == sha => Ci::Merged(commit.oid.clone()),
                _ => Ci::Stuck(format!(
                    "pull request {number} was merged with another commit: {url}. /cancel ends this job"
                )),
            };
        }
        if v.state != "OPEN" {
            return Ci::Stuck(format!("pull request {number} was closed: {url}"));
        }
        if v.base_ref_name != self.base {
            return Ci::Stuck(format!("pull request {number} now goes to {}, not {}", v.base_ref_name, self.base));
        }
        if v.head_ref_oid != sha {
            return Ci::Foreign(format!(
                "pull request {number} shows commit {}, which this job did not make; it expected {}. {url}\nPut the \
                 branch back and use /retry, or finish it on GitHub and end this job with /cancel",
                short(&v.head_ref_oid),
                short(sha)
            ));
        }
        let all: &[Status] = v.status_check_rollup.as_deref().unwrap_or_default();
        // GitHub cancels a run when a newer one takes its place, and shows both.
        let is_over = |old: &Status| old.light() == Light::Broken && all.iter().any(|new| new.replaces(old));
        let checks: Vec<&Status> = all.iter().filter(|check| !is_over(check)).collect();
        let named = |light| {
            let names: Vec<&str> = checks.iter().filter(|c| c.light() == light).map(|c| c.name()).collect();
            (!names.is_empty()).then(|| names.join(", "))
        };
        if let Some(names) = named(Light::Red) {
            return Ci::Failed(format!("CI failed: {names}."));
        }
        if let Some(names) = named(Light::Broken) {
            return Ci::Stuck(format!("CI did not finish properly: {names}. Start it again on GitHub: {url}"));
        }
        if let Some(names) = named(Light::Yellow) {
            return Ci::Pending(format!("CI is running: {names}"));
        }
        let missing: Vec<&str> =
            self.required.iter().filter(|r| !checks.iter().any(|c| c.name() == *r)).map(String::as_str).collect();
        if !missing.is_empty() {
            return Ci::Absent(format!("CI has not started: {}", missing.join(", ")));
        }
        // What was skipped is fine, but it is no evidence.
        let has_run = |c: &&&Status| c.state.is_some() || c.conclusion.as_deref() == Some("SUCCESS");
        let skipped: Vec<&str> = self
            .required
            .iter()
            .map(String::as_str)
            .filter(|r| !checks.iter().filter(has_run).any(|c| c.name() == *r))
            .collect();
        if !skipped.is_empty() {
            return Ci::Stuck(format!("CI that has to run was skipped: {}: {url}", skipped.join(", ")));
        }
        if !self.allow_no_ci && !checks.iter().any(|c| has_run(&c)) {
            return Ci::Absent("no CI has started".into());
        }
        if v.review_decision.as_deref() == Some("CHANGES_REQUESTED") {
            return Ci::Stuck(format!("a person asked for changes on GitHub: {url}"));
        }
        if v.review_decision.as_deref() == Some("REVIEW_REQUIRED") {
            return Ci::Pending(format!("a review on GitHub is required: {url}"));
        }
        if v.is_draft {
            return Ci::Stuck(format!("pull request {number} is a draft: {url}"));
        }
        match (v.mergeable.as_str(), v.merge_state_status.as_str()) {
            ("CONFLICTING", _) | (_, "DIRTY") => {
                Ci::Stuck(format!("it conflicts with {}: {url}\n{YOURSELF}", self.base))
            }
            (_, "BEHIND") => {
                Ci::Stuck(format!("{} has moved on and the branch must be up to date: {url}\n{YOURSELF}", self.base))
            }
            (_, "BLOCKED") => Ci::Stuck(format!("the rules of the repository do not allow the merge yet: {url}")),
            ("MERGEABLE", "CLEAN" | "HAS_HOOKS") => {
                let names: Vec<&str> = checks.iter().map(|c| c.name()).collect();
                Ci::Passed(if names.is_empty() { "no CI configured".into() } else { names.join(", ") })
            }
            _ => Ci::Pending("GitHub is still working out whether it can be merged".into()),
        }
    }

    /// Merge exactly `sha`, if everything still holds. The result says what is
    /// true afterwards.
    pub async fn merge(&self, number: i64, sha: &str) -> Result<Ci> {
        match self.status(number, sha).await? {
            Ci::Passed(_) => {}
            other => return Ok(other),
        }
        let method = match self.method {
            MergeMethod::Squash => "--squash",
            MergeMethod::Merge => "--merge",
            MergeMethod::Rebase => "--rebase",
        };
        let merged = self.gh(&["pr", "merge", &number.to_string(), method, "--match-head-commit", sha], None).await;
        for attempt in 0..5 {
            if let Ci::Merged(commit) = self.status(number, sha).await? {
                return Ok(Ci::Merged(commit));
            }
            if merged.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
        }
        Err(merged.err().unwrap_or_else(|| anyhow::anyhow!("GitHub accepted the merge but does not show it yet")))
    }

    /// A command about the repository, whatever folder it runs in.
    async fn gh(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        self.run(&[args, &["--repo", &self.repo]].concat(), input).await
    }

    async fn run(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let mut command = Command::new(&self.server.gh);
        clean_env(&mut command, &REMOTE_ENV);
        command
            .args(args)
            .current_dir(&self.server.project)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().context("cannot run gh")?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let input = input.unwrap_or_default().to_owned();
        let out = tokio::time::timeout(LIMIT, async move {
            // Small enough for the pipe, and gh reads it before it answers.
            let _ = stdin.write_all(input.as_bytes()).await;
            drop(stdin);
            child.wait_with_output().await
        });
        let out = out.await.context("gh did not answer in time")??;
        if !out.status.success() {
            bail!("gh: {}", redact(&clip(String::from_utf8_lossy(&out.stderr).trim(), 400)));
        }
        Ok(redact(&String::from_utf8_lossy(&out.stdout)))
    }
}

/// The same variable decides where `gh` works.
fn host() -> String {
    std::env::var("GH_HOST").ok().filter(|host| !host.is_empty()).unwrap_or_else(|| "github.com".into())
}

/// The open pull request from our own repository. Somebody else may have one
/// from a branch of the same name in a copy of it.
fn own_pr(found: &[Value]) -> Option<Pr> {
    let own = found.iter().find(|pr| pr["isCrossRepository"] == Value::Bool(false))?;
    Some(Pr { number: own["number"].as_i64()?, url: own["url"].as_str()?.into() })
}

/// `https://github.com/o/r.git`, `git@github.com:o/r`, `ssh://git@host/o/r`.
/// `host` is where `gh` works. An SSH alias such as `git@github.com-work:o/r`
/// is fine as well: with a dot in it, it would be another host.
fn points_to(url: &str, host: &str, repo: &str) -> bool {
    let (is_ssh, rest) = match (url.strip_prefix("https://"), url.strip_prefix("ssh://")) {
        (Some(rest), _) => (false, rest.split_once('/')),
        (_, Some(rest)) => (true, rest.split_once('/')),
        _ if url.contains("://") => return false,
        _ => (true, url.split_once(':')),
    };
    let Some((place, path)) = rest else { return false };
    let place = place.rsplit_once('@').map_or(place, |(_, place)| place);
    let place = place.split_once(':').map_or(place, |(place, _)| place).to_lowercase();
    let host = host.to_lowercase();
    let alias = place.strip_prefix(&format!("{host}-")).is_some_and(|name| !name.is_empty() && !name.contains('.'));
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    (place == host || (is_ssh && (alias || place == format!("ssh.{host}")))) && path.eq_ignore_ascii_case(repo)
}

fn run_id(url: &str) -> Option<&str> {
    let id = url.split_once("/actions/runs/")?.1.split('/').next()?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn github(required: &[&str]) -> GitHub {
        GitHub {
            server: Server {
                project: "/".into(),
                remote: "origin".into(),
                host: "github.com".into(),
                gh: "/bin/false".into(),
            },
            repo: "o/r".into(),
            base: "main".into(),
            method: MergeMethod::Squash,
            required: required.iter().map(ToString::to_string).collect(),
            allow_no_ci: false,
        }
    }

    fn judge(required: &[&str], change: Value) -> Ci {
        let mut view = json!({
            "number": 3, "url": "https://github.com/o/r/pull/3", "state": "OPEN", "headRefOid": "aaa",
            "headRefName": "job/J-00001", "baseRefName": "main", "mergeable": "MERGEABLE",
            "mergeStateStatus": "CLEAN", "reviewDecision": "", "isDraft": false, "mergeCommit": null,
            "statusCheckRollup": [{ "__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS" }],
        });
        view.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
        github(required).judge(&serde_json::from_value(view).unwrap(), "aaa")
    }

    fn check(name: &str, status: &str, conclusion: &str) -> Value {
        json!({ "name": name, "status": status, "conclusion": conclusion })
    }

    #[test]
    fn only_a_green_pull_request_with_this_commit_passes() {
        assert!(matches!(judge(&["test"], json!({})), Ci::Passed(_)));
        for (change, why) in [
            (json!({ "statusCheckRollup": [] }), "no CI"),
            (json!({ "statusCheckRollup": null }), "no CI"),
            (json!({ "statusCheckRollup": [check("test", "IN_PROGRESS", "")] }), "running"),
            (json!({ "statusCheckRollup": [{ "context": "test", "state": "PENDING" }] }), "running"),
            (json!({ "statusCheckRollup": [check("lint", "COMPLETED", "SUCCESS")] }), "a required check is missing"),
            (json!({ "mergeStateStatus": "UNKNOWN", "mergeable": "UNKNOWN" }), "unknown"),
            (json!({ "reviewDecision": "REVIEW_REQUIRED" }), "review"),
        ] {
            assert!(matches!(judge(&["test"], change), Ci::Pending(_) | Ci::Absent(_)), "{why}");
        }
    }

    #[test]
    fn a_red_check_is_for_the_agents_and_the_rest_for_the_owner() {
        let red = json!({ "statusCheckRollup": [check("test", "COMPLETED", "FAILURE"), check("x", "QUEUED", "")] });
        assert!(matches!(judge(&[], red), Ci::Failed(why) if why.contains("test")));
        for change in [
            json!({ "statusCheckRollup": [check("test", "COMPLETED", "CANCELLED")] }),
            json!({ "statusCheckRollup": [check("test", "COMPLETED", "STARTUP_FAILURE")] }),
            json!({ "state": "CLOSED" }),
            json!({ "baseRefName": "release" }),
            json!({ "mergeStateStatus": "BEHIND" }),
            json!({ "mergeStateStatus": "BLOCKED" }),
            json!({ "mergeable": "CONFLICTING", "mergeStateStatus": "DIRTY" }),
            json!({ "reviewDecision": "CHANGES_REQUESTED" }),
            json!({ "isDraft": true }),
            json!({ "state": "MERGED", "headRefOid": "bbb", "mergeCommit": { "oid": "ccc" } }),
        ] {
            let result = judge(&[], change.clone());
            assert!(matches!(result, Ci::Stuck(_)), "{change} gave {result:?}");
        }
        let skipped = json!({ "statusCheckRollup": [check("test", "COMPLETED", "SKIPPED")] });
        assert!(matches!(judge(&["test"], skipped.clone()), Ci::Stuck(_)), "a required check was skipped");
        assert!(matches!(judge(&[], skipped), Ci::Absent(_)), "nothing has really run");
        assert!(matches!(judge(&[], json!({ "headRefOid": "bbb" })), Ci::Foreign(_)));
        let merged = json!({ "state": "MERGED", "mergeCommit": { "oid": "ccc" } });
        assert_eq!(judge(&[], merged), Ci::Merged("ccc".into()));
    }

    #[test]
    fn a_run_that_a_newer_one_replaced_does_not_count() {
        let run = |workflow: &str, minute: u8, status: &str, conclusion: &str| {
            let started = format!("2026-12-17T10:{minute:02}:00Z");
            json!({ "name": "test", "workflowName": workflow, "startedAt": started, "status": status, "conclusion": conclusion })
        };
        let judge = |runs: &[Value]| judge(&["test"], json!({ "statusCheckRollup": runs }));
        let cancelled = run("ci", 1, "COMPLETED", "CANCELLED");
        assert!(matches!(judge(&[cancelled.clone(), run("ci", 2, "COMPLETED", "SUCCESS")]), Ci::Passed(_)));
        assert!(matches!(judge(&[run("ci", 2, "COMPLETED", "SUCCESS"), cancelled.clone()]), Ci::Passed(_)));
        let mut waiting = run("ci", 0, "QUEUED", "");
        waiting["startedAt"] = json!("0001-01-01T00:00:00Z");
        assert!(matches!(judge(&[cancelled.clone(), waiting]), Ci::Pending(_)));
        for other in [run("ci", 0, "COMPLETED", "SUCCESS"), run("other", 2, "COMPLETED", "SUCCESS")] {
            assert!(matches!(judge(&[cancelled.clone(), other]), Ci::Stuck(_)), "not a newer run of it");
        }
        let failed = run("ci", 1, "COMPLETED", "FAILURE");
        assert!(matches!(judge(&[failed, run("ci", 2, "COMPLETED", "SUCCESS")]), Ci::Failed(_)), "red stays red");
    }

    #[test]
    fn a_remote_has_to_be_the_configured_repository() {
        for url in [
            "https://github.com/o/r.git",
            "git@github.com:O/R.git",
            "git@github.com-work:o/r",
            "ssh://git@github.com/o/r/",
            "ssh://git@ssh.github.com:443/o/r.git",
        ] {
            assert!(points_to(url, "github.com", "o/r"), "{url}");
        }
        for url in [
            "https://github.com/foo/r",
            "https://github.com/no/r",
            "https://github.com/x/o/r",
            "https://github.com.evil.example/o/r",
            "https://evil.example/github/o/r",
            "https://github.com@evil.example/o/r",
            "https://github.com-work/o/r",
            "git@github.com-x.evil.example:o/r",
            "http://github.com/o/r",
            "file://github.com/o/r",
            "/srv/github/o/r",
            "o/r",
            "",
        ] {
            assert!(!points_to(url, "github.com", "o/r"), "{url}");
        }
        assert!(points_to("https://git.example/o/r", "git.example", "o/r"));
    }

    #[test]
    fn a_pull_request_from_a_copy_is_not_ours() {
        let pr = |number: i64, copy: bool| json!({ "number": number, "url": "u", "isCrossRepository": copy });
        assert_eq!(own_pr(&[pr(1, true), pr(2, false)]).unwrap().number, 2);
        assert_eq!(own_pr(&[pr(1, true)]), None);
        assert_eq!(own_pr(&[json!({ "number": 3, "url": "u" })]), None, "it does not say");
    }

    #[test]
    fn run_numbers_are_taken_from_links_of_github_actions_only() {
        assert_eq!(run_id("https://github.com/o/r/actions/runs/123/job/4"), Some("123"));
        assert_eq!(run_id("https://github.com/o/r/actions/runs/--web/job/4"), None);
        assert_eq!(run_id("https://ci.example/1"), None);
    }
}
