//! TOML configuration. The file holds no secrets, only the names of the
//! environment variables that do.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::agents::process::Groups;
use crate::domain::{Access, Agent, Completion, Mode};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub telegram: Telegram,
    #[serde(default)]
    pub orchestration: Orchestration,
    #[serde(default)]
    pub integration: Integration,
    pub agents: BTreeMap<Agent, AgentSettings>,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub security: Security,
    #[serde(default)]
    pub projects: BTreeMap<String, Project>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    /// Name of the variable that holds the token of the controller bot.
    #[serde(default = "default_token_env")]
    pub bot_token_env: String,
    /// Forum supergroups. New jobs open a topic in the group they come from.
    pub allowed_chat_ids: Vec<i64>,
    pub owner_user_ids: Vec<u64>,
    /// An ordinary message in General starts a job.
    #[serde(default = "yes")]
    pub new_job_from_general: bool,
    #[serde(default)]
    pub auto_close_completed_topics: bool,
    /// Both are how this program works; a file that says otherwise is refused.
    #[serde(default = "yes")]
    pub forum_topics: bool,
    #[serde(default = "yes")]
    pub polling: bool,
    /// Only `single` exists: one bot speaks for all agents, with labels.
    #[serde(default)]
    pub identity_mode: IdentityMode,
    /// A topic that shows what the agents write to each other.
    pub audit_thread_id: Option<i32>,
    /// A topic that gets a list of all open jobs every few hours.
    pub status_thread_id: Option<i32>,
    #[serde(default = "four")]
    pub status_every_hours: u32,
    /// Only for tests or a Bot API server of your own.
    pub api_url: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityMode {
    #[default]
    Single,
}

/// How agents are connected. Decided in `docs/adr/0001-agent-integration.md`;
/// only one way is built.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Integration {
    pub strategy: Strategy,
    /// The GitHub command line program, for pull requests.
    pub github_cli: String,
}

impl Default for Integration {
    fn default() -> Self {
        Self { strategy: Strategy::default(), github_cli: "gh".into() }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    #[default]
    OfficialAcpNative,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Orchestration {
    /// Who leads a new job: the first of these that is usable.
    pub lead_priority: Vec<Agent>,
    /// Who writes the code, if the plan does not say.
    pub implementer_priority: Vec<Agent>,
    /// Who is asked first to review plans and code.
    pub reviewer_priority: Vec<Agent>,
    /// Who is asked first to audit a supervised job. Without it, the same as
    /// `reviewer_priority`.
    pub auditor_priority: Option<Vec<Agent>>,
    pub default_mode: Mode,
    /// Jobs with a running turn. The others wait for their place.
    pub max_running_jobs: usize,
    pub max_active_turns: usize,
    /// Tasks agents may create in one job, besides those of the workflow.
    pub max_child_tasks: i64,
    pub max_delegation_depth: i64,
    pub max_repair_rounds: i64,
    pub max_plan_rounds: i64,
    /// 1: independent plans only. 2: the authors also criticise each other.
    pub max_council_rounds: i64,
    /// Agent turns of one job before it stops and asks you.
    pub max_job_turns: i64,
    pub turn_timeout_seconds: u64,
    pub idle_session_seconds: u64,
    pub start_timeout_seconds: u64,
    pub cancel_grace_seconds: u64,
    pub allow_self_review_as_independent: bool,
}

impl Default for Orchestration {
    fn default() -> Self {
        use Agent::{Agy, Claude, Codex, OpenCode};
        Self {
            lead_priority: vec![Claude, Codex, OpenCode, Agy],
            implementer_priority: vec![Codex, OpenCode, Claude, Agy],
            reviewer_priority: vec![Codex, Claude, OpenCode, Agy],
            auditor_priority: None,
            default_mode: Mode::Full,
            max_running_jobs: 2,
            max_active_turns: 3,
            max_child_tasks: 12,
            max_delegation_depth: 2,
            max_repair_rounds: 3,
            max_plan_rounds: 3,
            max_council_rounds: 2,
            max_job_turns: 60,
            turn_timeout_seconds: 1_800,
            idle_session_seconds: 300,
            start_timeout_seconds: 60,
            cancel_grace_seconds: 10,
            allow_self_review_as_independent: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSettings {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Without it: `claude-agent-acp`, `codex`, `opencode` or `agy`.
    pub command: Option<String>,
    /// Without it: what the agent needs to speak its protocol.
    pub args: Option<Vec<String>>,
    #[serde(default = "one")]
    pub max_active_turns: usize,
    /// Extra variables to copy from our environment, by name.
    #[serde(default)]
    pub env_pass: Vec<String>,
    /// Extra variables with fixed, non-secret values.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// ACP session mode for read-only and for writing turns. If one is set and
    /// the agent does not offer it, the turn fails.
    pub read_only_mode: Option<String>,
    pub write_mode: Option<String>,
    /// False if this agent cannot be trusted to stay inside its folder.
    #[serde(default = "yes")]
    pub can_write: bool,
    /// Offer our tools over MCP. Without it the agent uses the block at the
    /// end of its reply, which does the same.
    #[serde(default = "yes")]
    pub mcp: bool,
    /// Codex only: permit API-key billing. Otherwise a key sign-in is refused
    /// instead of silently costing money per token.
    #[serde(default)]
    pub allow_api_key: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Storage {
    pub path: PathBuf,
    pub artifact_dir: PathBuf,
    /// Worktrees of jobs.
    pub workspace_dir: PathBuf,
    /// Finished jobs are deleted after this; 0 keeps them. Their branches and
    /// worktrees stay in any case.
    pub retention_days: u32,
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            path: "~/.local/share/clawmesh/state.sqlite3".into(),
            artifact_dir: "~/.local/share/clawmesh/artifacts".into(),
            workspace_dir: "~/.local/share/clawmesh/workspaces".into(),
            retention_days: 90,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Security {
    pub require_plan_approval: bool,
    pub require_push_approval: bool,
    /// These five cannot be changed. They are here so that a file that tries
    /// to is refused instead of ignored.
    pub require_merge_approval: bool,
    pub allow_force_push: bool,
    pub allow_production_deploy: bool,
    pub redact_telegram_output: bool,
    pub allow_untrusted_skill_scripts: bool,
    pub approval_hours: u32,
    /// For a single command or edit an agent asks for during a turn.
    pub permission_minutes: u32,
}

impl Default for Security {
    fn default() -> Self {
        Self {
            require_plan_approval: true,
            require_push_approval: true,
            require_merge_approval: true,
            allow_force_push: false,
            allow_production_deploy: false,
            redact_telegram_output: true,
            allow_untrusted_skill_scripts: false,
            approval_hours: 72,
            permission_minutes: 10,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub path: PathBuf,
    #[serde(default = "main_branch")]
    pub base_branch: String,
    #[serde(default = "local_only")]
    pub completion: Completion,
    /// The mode of a new job of this project that names none. Without it,
    /// `orchestration.default_mode`.
    #[serde(default)]
    pub default_mode: Option<Mode>,
    #[serde(default = "all_agents")]
    pub allowed_agents: Vec<Agent>,
    /// Names of `commands` that must pass before a job goes on.
    #[serde(default)]
    pub required_checks: Vec<String>,
    #[serde(default)]
    pub commands: BTreeMap<String, Check>,
    /// Put in front of every check, for example `["bwrap", …]`.
    #[serde(default)]
    pub check_sandbox: Vec<String>,
    /// Tests run code of the repository, written by agents. Say so here if
    /// they may run with the rights of this service.
    #[serde(default)]
    pub allow_unsandboxed_checks: bool,
    /// Extra variables for checks, by name.
    #[serde(default)]
    pub check_env_pass: Vec<String>,
    /// Agents may change `.claude`, `.mcp.json` and the like, which can make the
    /// next agent run things without asking.
    #[serde(default)]
    pub allow_agent_files: bool,
    /// Small jobs go ahead without an approved plan.
    #[serde(default)]
    pub quick_skips_plan_approval: bool,
    /// `owner/name` on GitHub; needed for pull requests.
    pub github: Option<String>,
    #[serde(default = "origin")]
    pub remote: String,
    #[serde(default)]
    pub merge_method: MergeMethod,
    /// CI checks that must have run and passed, by name.
    #[serde(default)]
    pub required_ci: Vec<String>,
    /// Accept a pull request for which no CI ran at all.
    #[serde(default)]
    pub allow_no_ci: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    #[default]
    Squash,
    Merge,
    Rebase,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub argv: Vec<String>,
    #[serde(default = "check_timeout")]
    pub timeout_seconds: u64,
}

fn yes() -> bool {
    true
}
fn one() -> usize {
    1
}
fn four() -> u32 {
    4
}
fn default_token_env() -> String {
    "CLAWMESH_BOT_TOKEN".into()
}
fn main_branch() -> String {
    "main".into()
}
fn origin() -> String {
    "origin".into()
}
fn local_only() -> Completion {
    Completion::LocalOnly
}
fn all_agents() -> Vec<Agent> {
    Agent::ALL.to_vec()
}
fn check_timeout() -> u64 {
    1_800
}

/// Flags that switch off an agent's own permission checks.
const FORBIDDEN_ARGS: [&str; 5] = [
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
    "--auto",
];

impl AgentSettings {
    pub fn command(&self, agent: Agent) -> &str {
        self.command.as_deref().unwrap_or(match agent {
            Agent::Claude => "claude-agent-acp",
            Agent::Codex => "codex",
            Agent::OpenCode => "opencode",
            Agent::Agy => "agy",
        })
    }

    pub fn args(&self, agent: Agent) -> Vec<String> {
        let usual: &[&str] = match agent {
            Agent::Claude => &[],
            Agent::Codex => &["app-server"],
            Agent::OpenCode | Agent::Agy => &["acp"],
        };
        self.args.clone().unwrap_or_else(|| usual.iter().map(ToString::to_string).collect())
    }

    pub fn mode(&self, access: Access) -> Option<&str> {
        match access {
            Access::ReadOnly => self.read_only_mode.as_deref(),
            Access::Write => self.write_mode.as_deref(),
        }
    }
}

impl Orchestration {
    pub fn turn_timeout(&self) -> Duration {
        Duration::from_secs(self.turn_timeout_seconds)
    }
    pub fn start_timeout(&self) -> Duration {
        Duration::from_secs(self.start_timeout_seconds)
    }
    pub fn cancel_grace(&self) -> Duration {
        Duration::from_secs(self.cancel_grace_seconds)
    }

    pub fn auditors(&self) -> &[Agent] {
        self.auditor_priority.as_deref().unwrap_or(&self.reviewer_priority)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("cannot read config file {}", path.display()))?;
        let base = path.parent().filter(|p| !p.as_os_str().is_empty());
        Self::parse(&text, base.unwrap_or(Path::new(".")))
            .with_context(|| format!("invalid config file {}", path.display()))
    }

    /// Relative paths are resolved against `base`.
    pub fn parse(text: &str, base: &Path) -> Result<Self> {
        let mut cfg: Config = toml::from_str(text)?;
        let base = std::path::absolute(base)?;
        for path in [&mut cfg.storage.path, &mut cfg.storage.artifact_dir, &mut cfg.storage.workspace_dir] {
            *path = real(&base.join(expand_home(path)?));
        }
        for (name, project) in &mut cfg.projects {
            project.path = base
                .join(expand_home(&project.path)?)
                .canonicalize()
                .with_context(|| format!("project {name}: path {}", project.path.display()))?;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Where the service notes which process groups it has started.
    pub fn groups(&self) -> Groups {
        Groups::new(self.storage.path.with_file_name("running"))
    }

    fn validate(&self) -> Result<()> {
        self.validate_telegram()?;
        self.validate_orchestration()?;
        self.validate_agents()?;
        self.validate_security()?;
        for (name, project) in &self.projects {
            self.validate_project(name, project).with_context(|| format!("project {name}"))?;
        }
        Ok(())
    }

    fn validate_telegram(&self) -> Result<()> {
        let t = &self.telegram;
        ensure!(!t.allowed_chat_ids.is_empty(), "telegram.allowed_chat_ids must not be empty");
        ensure!(
            t.allowed_chat_ids.iter().all(|id| *id <= -1_000_000_000_000),
            "telegram.allowed_chat_ids: the id of a supergroup starts with -100"
        );
        ensure!(!t.owner_user_ids.is_empty(), "telegram.owner_user_ids must not be empty");
        ensure!(t.forum_topics, "telegram.forum_topics = false is not supported: every job has its topic");
        ensure!(t.polling, "telegram.polling = false is not supported: there is no webhook");
        ensure!(t.status_every_hours >= 1, "telegram.status_every_hours must be at least 1");
        let extra: Vec<i32> = [t.audit_thread_id, t.status_thread_id].into_iter().flatten().collect();
        ensure!(extra.iter().all(|id| *id > 1), "a topic id must be greater than 1, which is General");
        Ok(())
    }

    fn validate_orchestration(&self) -> Result<()> {
        let o = &self.orchestration;
        ensure!(!o.lead_priority.is_empty(), "orchestration.lead_priority must not be empty");
        for (name, list) in [
            ("lead_priority", &o.lead_priority),
            ("implementer_priority", &o.implementer_priority),
            ("reviewer_priority", &o.reviewer_priority),
            ("auditor_priority", o.auditor_priority.as_ref().unwrap_or(&vec![])),
        ] {
            let unique: BTreeSet<_> = list.iter().collect();
            ensure!(unique.len() == list.len(), "orchestration.{name} names an agent twice");
        }
        ensure!(o.max_running_jobs >= 1 && o.max_active_turns >= 1, "orchestration: limits must be at least 1");
        ensure!(
            o.max_child_tasks >= 0 && o.max_delegation_depth >= 0 && o.max_repair_rounds >= 0,
            "orchestration: limits must not be negative"
        );
        ensure!(o.max_plan_rounds >= 1 && o.max_job_turns >= 1, "orchestration: limits must be at least 1");
        ensure!((1..=2).contains(&o.max_council_rounds), "orchestration.max_council_rounds must be 1 or 2");
        ensure!(
            o.turn_timeout_seconds >= 1 && o.start_timeout_seconds >= 1,
            "orchestration: timeouts must be at least 1 second"
        );
        Ok(())
    }

    fn validate_agents(&self) -> Result<()> {
        ensure!(self.agents.values().any(|a| a.enabled), "enable at least one agent");
        for (agent, settings) in &self.agents {
            ensure!(settings.max_active_turns >= 1, "agent {agent}: max_active_turns must be at least 1");
            if let Some(arg) = settings.args.iter().flatten().find(|a| {
                let flag = a.split('=').next().unwrap_or(a);
                FORBIDDEN_ARGS.contains(&flag)
            }) {
                bail!("agent {agent}: {arg} disables permission checks and is not allowed");
            }
            let token = &self.telegram.bot_token_env;
            let mut names = settings.env_pass.iter().chain(settings.env.keys());
            ensure!(!names.any(|v| v == token), "agent {agent}: {token} is the bot token and must not reach an agent");
            if !settings.enabled {
                continue;
            }
            let binary = Path::new(settings.command(*agent)).file_name().and_then(|n| n.to_str());
            ensure!(
                binary != Some("opencode") || opencode_is_limited(&settings.env),
                "agent {agent}: OpenCode allows every tool by default; in its env, set the permission \"*\" to \
                 \"deny\" in OPENCODE_CONFIG_CONTENT, name what it may ask for, and set OPENCODE_DISABLE_PROJECT_CONFIG = \"1\" \
                 (see config.example.toml)"
            );
            ensure!(
                binary != Some("claude-agent-acp")
                    || (settings.read_only_mode.is_some() && settings.write_mode.is_some()),
                "agent {agent}: the Claude adapter may start in its auto-approving mode; set read_only_mode and \
                 write_mode (see config.example.toml)"
            );
        }
        Ok(())
    }

    fn validate_security(&self) -> Result<()> {
        let s = &self.security;
        for (fixed, name) in [
            (s.require_merge_approval, "require_merge_approval = false"),
            (!s.allow_force_push, "allow_force_push = true"),
            (!s.allow_production_deploy, "allow_production_deploy = true"),
            (s.redact_telegram_output, "redact_telegram_output = false"),
            (!s.allow_untrusted_skill_scripts, "allow_untrusted_skill_scripts = true"),
        ] {
            ensure!(fixed, "security.{name} is not supported");
        }
        ensure!(s.approval_hours >= 1 && s.permission_minutes >= 1, "security: approval times must be at least 1");
        Ok(())
    }

    fn validate_project(&self, name: &str, p: &Project) -> Result<()> {
        ensure!(
            !name.is_empty()
                && name.len() <= 32
                && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_".contains(c)),
            "use at most 32 lowercase letters, digits, - and _ for the name"
        );
        ensure!(p.path.is_dir(), "path is not a directory");
        let home = std::env::var_os("HOME").map(PathBuf::from);
        ensure!(
            p.path.parent().is_some() && Some(&p.path) != home.as_ref(),
            "refusing to expose the filesystem root or the home directory"
        );
        for own in [&self.storage.path, &self.storage.artifact_dir, &self.storage.workspace_dir] {
            ensure!(!own.starts_with(&p.path), "it contains {}; move that elsewhere", own.display());
        }
        ensure!(is_branch(&p.base_branch), "base_branch {:?} is not a branch name", p.base_branch);
        ensure!(!p.remote.is_empty() && !p.remote.starts_with('-'), "remote {:?} is not a name", p.remote);
        ensure!(
            p.allowed_agents.iter().any(|a| self.agents.get(a).is_some_and(|s| s.enabled)),
            "none of its allowed_agents is enabled"
        );
        ensure!(!p.check_env_pass.contains(&self.telegram.bot_token_env), "checks must not get the bot token");
        for (check, command) in &p.commands {
            ensure!(command.argv.first().is_some_and(|a| !a.is_empty()), "command {check}: argv must not be empty");
            ensure!(command.timeout_seconds >= 1, "command {check}: timeout_seconds must be at least 1");
        }
        for check in &p.required_checks {
            ensure!(
                p.commands.contains_key(check),
                "required check {check:?} has no [projects.{name}.commands.{check}]"
            );
        }
        ensure!(
            !p.check_sandbox.first().is_some_and(|program| is_of_repository(program)),
            "check_sandbox must not be a file of the repository, because agents can change it"
        );
        ensure!(
            p.required_checks.is_empty() || !p.check_sandbox.is_empty() || p.allow_unsandboxed_checks,
            "checks run code that agents wrote; give a check_sandbox, or set allow_unsandboxed_checks = true"
        );
        if p.completion != Completion::LocalOnly {
            let slug = p.github.as_deref().context("pull requests need github = \"owner/name\"")?;
            ensure!(is_slug(slug), "github {slug:?} must look like owner/name");
        }
        Ok(())
    }
}

/// Follow symlinks as far as the path exists, so that two names of the same
/// place are recognised.
fn real(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let (Ok(found), Ok(rest)) = (ancestor.canonicalize(), path.strip_prefix(ancestor)) {
            return if rest.as_os_str().is_empty() { found } else { found.join(rest) };
        }
    }
    path.to_owned()
}

fn is_slug(slug: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty() && !s.starts_with(['-', '.']) && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    };
    slug.split_once('/').is_some_and(|(owner, name)| part(owner) && part(name))
}

/// Strict enough that a name cannot be taken for an option or a revision range.
fn is_branch(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.contains("..")
        && !name.contains("//")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
}

fn expand_home(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(rest)),
        Err(_) => Ok(path.to_owned()),
    }
}

/// Whether OpenCode may use only the tools that are named. `OPENCODE_PERMISSION`
/// does not count, version 2 ignores it, and "ask" is not enough, because some of
/// its tools never ask. A project's own configuration has to be off, because it
/// would win over ours and can start programs.
fn opencode_is_limited(env: &BTreeMap<String, String>) -> bool {
    let config = env.get("OPENCODE_CONFIG_CONTENT").and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok());
    let is_limited = config.is_some_and(|c| c["permission"]["*"] == "deny");
    is_limited && env.get("OPENCODE_DISABLE_PROJECT_CONFIG").is_some_and(|v| v == "1" || v == "true")
}

/// Whether a program is named by its place in the folder of a project, such as
/// `./scripts/test.sh`.
pub fn is_of_repository(command: &str) -> bool {
    command.contains('/') && !command.starts_with('/')
}

/// Find an executable the way a shell would. Returns None if it is missing.
pub fn resolve_command(command: &str) -> Option<PathBuf> {
    if command.contains('/') {
        let path = PathBuf::from(command);
        return (path.is_absolute() && is_runnable(&path)).then_some(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(command))
        .find(|p| is_runnable(p))
}

pub fn is_runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A small valid configuration with one project in `dir`.
#[cfg(test)]
pub fn sample(dir: &Path, project: &str) -> Config {
    let _ = std::fs::create_dir(dir.join("demo"));
    let text = format!(
        "[telegram]\nallowed_chat_ids = [-1001234567890]\nowner_user_ids = [7]\n\
         [storage]\npath = \"data/state.sqlite3\"\nartifact_dir = \"data/artifacts\"\nworkspace_dir = \"data/work\"\n\
         [agents.claude]\ncommand = \"/bin/cat\"\n[agents.codex]\ncommand = \"/bin/cat\"\n\
         [agents.opencode]\ncommand = \"/bin/cat\"\n[agents.agy]\ncommand = \"/bin/cat\"\ncan_write = false\n\
         [projects.demo]\npath = \"demo\"\n{project}\n"
    );
    Config::parse(&text, dir).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "[telegram]\nallowed_chat_ids = [-1001234567890]\nowner_user_ids = [7]\n";
    const CODEX: &str = "[agents.codex]\n";

    fn parse(text: &str) -> Result<Config, String> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        Config::parse(text, dir.path()).map_err(|e| format!("{e:#}"))
    }

    fn refuses(text: &str, why: &str) {
        let error = parse(text).expect_err(text);
        assert!(error.contains(why), "{error:?} does not mention {why:?}");
    }

    #[test]
    fn the_defaults_are_those_of_the_specification() {
        let cfg = parse(&format!("{HEAD}{CODEX}")).unwrap();
        let o = &cfg.orchestration;
        assert_eq!(o.lead_priority, [Agent::Claude, Agent::Codex, Agent::OpenCode, Agent::Agy]);
        assert_eq!((o.max_running_jobs, o.max_active_turns, o.default_mode), (2, 3, Mode::Full));
        assert_eq!((o.max_child_tasks, o.max_delegation_depth, o.max_repair_rounds), (12, 2, 3));
        assert_eq!((o.turn_timeout_seconds, o.idle_session_seconds), (1_800, 300));
        assert!(!o.allow_self_review_as_independent);
        let s = &cfg.security;
        assert!(s.require_plan_approval && s.require_push_approval && s.require_merge_approval);
        assert_eq!(cfg.telegram.bot_token_env, "CLAWMESH_BOT_TOKEN");
        assert!(cfg.storage.path.ends_with(".local/share/clawmesh/state.sqlite3") && cfg.storage.path.is_absolute());
    }

    #[test]
    fn the_example_file_is_valid() {
        let example = include_str!("../config.example.toml").replace("/srv/projects/example", "demo");
        let cfg = parse(&example).unwrap();
        assert_eq!(cfg.agents.len(), 4);
        assert_eq!(cfg.projects["example"].required_checks, ["fmt", "lint", "test"]);
    }

    #[test]
    fn safety_settings_cannot_be_switched_off() {
        for line in [
            "require_merge_approval = false",
            "allow_force_push = true",
            "allow_production_deploy = true",
            "redact_telegram_output = false",
            "allow_untrusted_skill_scripts = true",
        ] {
            refuses(&format!("{HEAD}{CODEX}[security]\n{line}\n"), line);
        }
        for flag in FORBIDDEN_ARGS {
            refuses(&format!("{HEAD}{CODEX}args = [\"{flag}=1\"]\n"), "permission checks");
        }
        refuses(&format!("{HEAD}{CODEX}env_pass = [\"CLAWMESH_BOT_TOKEN\"]\n"), "bot token");
        refuses(&format!("{HEAD}[agents.opencode]\n"), "OPENCODE_CONFIG_CONTENT");
        let opencode = |all: &str| {
            let config = format!("OPENCODE_CONFIG_CONTENT = '{{\"permission\":{{\"*\":\"{all}\"}}}}'");
            format!("{HEAD}[agents.opencode.env]\nOPENCODE_DISABLE_PROJECT_CONFIG = \"1\"\n{config}\n")
        };
        refuses(&opencode("ask"), "OPENCODE_CONFIG_CONTENT");
        assert!(parse(&opencode("deny")).is_ok());
        refuses(&format!("{HEAD}[agents.claude]\n"), "read_only_mode");
    }

    #[test]
    fn unknown_names_are_errors() {
        refuses(&format!("{HEAD}{CODEX}[orchestration]\nmax_turn = 3\n"), "max_turn");
        refuses(&format!("{HEAD}[agents.gemini]\n"), "gemini");
        refuses(&format!("{HEAD}identity_mode = \"separate\"\n{CODEX}"), "separate");
        refuses(&format!("{HEAD}polling = false\n{CODEX}"), "webhook");
        refuses(&format!("{HEAD}{CODEX}[integration]\nstrategy = \"saddler\"\n"), "saddler");
    }

    #[test]
    fn a_project_states_its_policy() {
        let project = |lines: &str| format!("{HEAD}{CODEX}[projects.demo]\npath = \"demo\"\n{lines}\n");
        assert!(parse(&project("")).is_ok());
        refuses(&project("completion = \"manual_merge\""), "owner/name");
        refuses(&project("completion = \"pr_only\"\ngithub = \"--repo/x\""), "owner/name");
        refuses(&project("required_checks = [\"test\"]"), "commands.test");
        let check = "required_checks = [\"test\"]\ncommands.test.argv = [\"true\"]";
        refuses(&project(check), "check_sandbox");
        assert!(parse(&project(&format!("{check}\nallow_unsandboxed_checks = true"))).is_ok());
        refuses(&project("check_sandbox = [\"./box.sh\"]"), "agents can change it");
        refuses(&project("allowed_agents = [\"agy\"]"), "allowed_agents");
        for branch in ["-f", "a..b", "", "main lane", "refs/heads/../x"] {
            refuses(&project(&format!("base_branch = \"{branch}\"")), "branch name");
        }
        refuses(&format!("{}[storage]\npath = \"demo/state\"\n", project("")), "move that elsewhere");
    }
}
