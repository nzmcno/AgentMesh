//! TOML configuration. The file holds no secrets, only the names of the
//! environment variables that do.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{COORDINATOR, Mode, OWNER};
use crate::scheduler::Cron;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub service: Service,
    pub telegram: Telegram,
    #[serde(default)]
    pub limits: Limits,
    pub agents: BTreeMap<String, Agent>,
    pub projects: BTreeMap<String, Project>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Service {
    pub worker_threads: usize,
    pub state_dir: PathBuf,
    pub max_active_turns: usize,
    /// Turns one agent may run at once, across all conversations.
    pub max_turns_per_agent: usize,
    pub max_live_processes: usize,
    pub queue_capacity: usize,
    pub idle_timeout_secs: u64,
    pub start_timeout_secs: u64,
    pub turn_timeout_secs: u64,
    /// For turns that change files, which include building and testing.
    pub write_timeout_secs: u64,
    pub cancel_grace_secs: u64,
    pub approval_timeout_secs: u64,
    /// Time zone of schedules, as an IANA name.
    pub timezone: String,
    /// Finished tasks and their messages are deleted after this; 0 keeps them.
    /// Decisions and notes always stay.
    pub retention_days: u32,
}

impl Default for Service {
    fn default() -> Self {
        Self {
            worker_threads: 2,
            state_dir: "state".into(),
            max_active_turns: 4,
            max_turns_per_agent: 2,
            max_live_processes: 4,
            queue_capacity: 128,
            idle_timeout_secs: 300,
            start_timeout_secs: 60,
            turn_timeout_secs: 900,
            write_timeout_secs: 3_600,
            cancel_grace_secs: 10,
            approval_timeout_secs: 600,
            timezone: "Europe/London".into(),
            retention_days: 90,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Telegram {
    pub chat_id: i64,
    pub owner_ids: Vec<u64>,
    /// The bot that receives group messages and posts approval buttons.
    pub receiver: String,
    /// Poll every bot instead of only the receiver; duplicates are dropped.
    #[serde(default)]
    pub poll_all: bool,
    /// Only for tests or a self-hosted Bot API server.
    pub api_url: Option<String>,
    /// Shows what the agents say to each other. Without it that is in the main
    /// chat as well.
    pub inner: Option<Place>,
    pub reports: Option<Reports>,
}

/// A chat, channel or topic that is only written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub chat_id: i64,
    pub topic_id: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reports {
    pub chat_id: i64,
    pub topic_id: Option<i32>,
    /// Minute, hour, day, month, weekday, in the time zone of the service.
    #[serde(default = "every_four_hours")]
    pub schedule: String,
    /// Who writes them. Without it a report is a plain list and costs no turn.
    pub agent: Option<String>,
}

fn every_four_hours() -> String {
    "0 */4 * * *".into()
}

impl Reports {
    pub fn place(&self) -> Place {
        Place { chat_id: self.chat_id, topic_id: self.topic_id }
    }
}

impl Telegram {
    /// Whether this place only shows things, so that nothing is read from it.
    pub fn is_display(&self, place: Place) -> bool {
        self.inner == Some(place) || self.reports.as_ref().is_some_and(|r| r.place() == place)
    }
}

/// Budget of one owner request, shared by everything that follows from it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_turns: i64,
    pub max_minutes: i64,
    pub max_generation: i64,
    pub max_delegations: i64,
    /// Rounds before voting, counting the independent proposals as the first.
    pub council_rounds: i64,
    pub review_rounds: i64,
    /// Budget of `/work` and `/implement`, instead of the two above.
    pub work_turns: i64,
    pub work_minutes: i64,
    /// Parts one piece of work may be divided into.
    pub max_parts: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 16,
            max_minutes: 30,
            max_generation: 8,
            max_delegations: 6,
            council_rounds: 3,
            review_rounds: 2,
            work_turns: 60,
            work_minutes: 240,
            max_parts: 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    Acp,
    CodexAppServer,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    /// False keeps the entry but never starts the agent. It needs no bot then.
    #[serde(default = "yes")]
    pub enabled: bool,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub protocol: Protocol,
    pub bot_token_env: String,
    /// What it is good at, in a few words. The others see this when they share
    /// out work.
    #[serde(default)]
    pub about: String,
    /// Extra variables to copy from our environment, by name.
    #[serde(default)]
    pub env_pass: Vec<String>,
    /// Extra variables with fixed, non-secret values.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// ACP session mode to select for read-only and for writing turns. If one
    /// is set and the agent does not offer it, the turn fails.
    pub read_only_mode: Option<String>,
    pub write_mode: Option<String>,
    /// Codex only: permit API-key billing. Otherwise a key sign-in is refused
    /// instead of silently costing money per token.
    #[serde(default)]
    pub allow_api_key: bool,
    /// Set to false if this runtime cannot be trusted to ask before writing.
    #[serde(default = "yes")]
    pub can_write: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub path: PathBuf,
    /// Allow `/work` and `/implement` here. Work happens in a separate Git worktree.
    #[serde(default)]
    pub writable: bool,
    /// Forum topic this project belongs to, if the group uses topics.
    pub topic_id: Option<i32>,
    #[serde(default = "default_mode")]
    pub mode: Mode,
}

fn default_mode() -> Mode {
    Mode::Auto
}

/// Flags that switch off an agent's own permission checks.
const FORBIDDEN_ARGS: [&str; 5] = [
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
    "--auto",
];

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
        cfg.service.state_dir = base.join(&cfg.service.state_dir);
        for (name, project) in &mut cfg.projects {
            project.path = base
                .join(&project.path)
                .canonicalize()
                .with_context(|| format!("project {name}: path {}", project.path.display()))?;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let s = &self.service;
        for (name, value) in [
            ("worker_threads", s.worker_threads),
            ("max_active_turns", s.max_active_turns),
            ("max_turns_per_agent", s.max_turns_per_agent),
            ("max_live_processes", s.max_live_processes),
            ("queue_capacity", s.queue_capacity),
        ] {
            ensure!(value >= 1, "service.{name} must be at least 1");
        }
        ensure!(
            s.start_timeout_secs >= 1 && s.turn_timeout_secs >= 1 && s.write_timeout_secs >= 1,
            "timeouts must be at least 1s"
        );

        s.time_zone()?;

        let l = &self.limits;
        ensure!(l.max_turns >= 1 && l.max_minutes >= 1 && l.max_generation >= 1, "limits must be at least 1");
        ensure!(l.council_rounds >= 2, "limits.council_rounds must be at least 2 (proposals + critique)");
        ensure!(l.review_rounds >= 1 && l.max_delegations >= 0, "invalid review or delegation limit");
        ensure!(l.work_turns >= 1 && l.work_minutes >= 1 && l.max_parts >= 1, "work limits must be at least 1");

        let t = &self.telegram;
        ensure!(t.chat_id <= -1_000_000_000_000, "telegram.chat_id must be a supergroup id (it starts with -100)");
        ensure!(!t.owner_ids.is_empty(), "telegram.owner_ids must not be empty");
        ensure!(
            self.agents.contains_key(&t.receiver),
            "telegram.receiver {:?} is not one of the configured agents",
            t.receiver
        );
        self.validate_rooms()?;

        let token_vars: Vec<&str> = self.agents.values().map(|a| a.bot_token_env.as_str()).collect();
        for (name, agent) in &self.agents {
            let valid = !name.is_empty()
                && name.len() <= 24
                && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            ensure!(valid, "agent name {name:?}: use lowercase letters, digits and _");
            if [OWNER, COORDINATOR, "all"].contains(&name.as_str()) {
                bail!("agent name {name:?} is reserved");
            }
            if let Some(arg) = agent.args.iter().find(|a| {
                let flag = a.split('=').next().unwrap_or(a);
                FORBIDDEN_ARGS.contains(&flag)
            }) {
                bail!("agent {name}: {arg} disables permission checks and is not allowed");
            }
            if let Some(var) = agent.env_pass.iter().chain(agent.env.keys()).find(|v| token_vars.contains(&v.as_str()))
            {
                bail!("agent {name}: {var} is a bot token and must not reach an agent process");
            }
            let binary = Path::new(&agent.command).file_name().and_then(|n| n.to_str());
            ensure!(
                binary != Some("opencode") || opencode_asks(&agent.env),
                "agent {name}: OpenCode allows every tool by default; in its env, set the permission \"*\" to \"ask\" \
                 in OPENCODE_CONFIG_CONTENT and set OPENCODE_DISABLE_PROJECT_CONFIG = \"1\" (see config.example.toml)"
            );
            ensure!(
                binary != Some("claude-agent-acp") || (agent.read_only_mode.is_some() && agent.write_mode.is_some()),
                "agent {name}: the Claude adapter may start in its auto-approving mode; set \
                 read_only_mode and write_mode (see config.example.toml)"
            );
            let shared = token_vars.iter().filter(|v| **v == agent.bot_token_env).count();
            ensure!(shared == 1, "bot_token_env {} is used by several agents", agent.bot_token_env);
        }

        ensure!(!self.projects.is_empty(), "configure at least one project");
        let home = std::env::var_os("HOME").map(PathBuf::from);
        for (name, project) in &self.projects {
            ensure!(project.path.is_dir(), "project {name}: path is not a directory");
            ensure!(
                project.path.parent().is_some() && Some(&project.path) != home.as_ref(),
                "project {name}: refusing to expose the filesystem root or the home directory"
            );
            ensure!(
                !self.service.state_dir.starts_with(&project.path),
                "project {name} contains the state directory; move service.state_dir elsewhere"
            );
            ensure!(project.mode != Mode::Implement, "project {name}: implement is a command, not a default mode");
        }
        Ok(())
    }

    fn validate_rooms(&self) -> Result<()> {
        let t = &self.telegram;
        let reports = t.reports.as_ref().map(|r| ("reports", r.place()));
        for (name, place) in t.inner.map(|p| ("inner", p)).into_iter().chain(reports) {
            ensure!(
                place.chat_id <= -1_000_000_000_000,
                "telegram.{name}.chat_id must be the id of a supergroup or channel (it starts with -100)"
            );
            let main = place.chat_id == t.chat_id;
            ensure!(
                !main || place.topic_id.is_some(),
                "telegram.{name} is the main chat; give it its own chat or topic"
            );
            ensure!(
                !main || self.projects.values().all(|p| p.topic_id != place.topic_id),
                "telegram.{name}: this topic belongs to a project"
            );
        }
        if let Some(r) = &t.reports {
            Cron::parse(&r.schedule).context("telegram.reports.schedule")?;
            if let Some(agent) = &r.agent {
                ensure!(self.agents.contains_key(agent), "telegram.reports.agent {agent:?} is not configured");
            }
        }
        Ok(())
    }

    /// Agents that are enabled and installed.
    pub fn available_agents(&self) -> Vec<String> {
        let usable = |a: &Agent| a.enabled && resolve_command(&a.command).is_some();
        self.agents.iter().filter(|(_, a)| usable(a)).map(|(n, _)| n.clone()).collect()
    }

    /// The project bound to a topic, else the first one without a topic, else
    /// the first one.
    pub fn default_project(&self, topic: Option<i32>) -> &str {
        let pick = |want: Option<i32>| self.projects.iter().find(|(_, p)| p.topic_id == want);
        topic
            .and_then(|t| pick(Some(t)))
            .or_else(|| pick(None))
            .or_else(|| self.projects.iter().next())
            .map(|(name, _)| name.as_str())
            .unwrap_or_default()
    }
}

/// Whether OpenCode is told to ask before it uses a tool. `OPENCODE_PERMISSION`
/// does not count, version 2 ignores it. A project's own configuration has to be
/// off, because it would win over ours and can start programs.
fn opencode_asks(env: &BTreeMap<String, String>) -> bool {
    let config = env.get("OPENCODE_CONFIG_CONTENT").and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok());
    let asks = config.is_some_and(|c| matches!(c["permission"]["*"].as_str(), Some("ask" | "deny")));
    asks && env.get("OPENCODE_DISABLE_PROJECT_CONFIG").is_some_and(|v| v == "1" || v == "true")
}

impl Service {
    pub fn time_zone(&self) -> Result<jiff::tz::TimeZone> {
        jiff::tz::TimeZone::get(&self.timezone).with_context(|| format!("service.timezone {:?}", self.timezone))
    }

    pub fn start_timeout(&self) -> Duration {
        Duration::from_secs(self.start_timeout_secs)
    }
    pub fn cancel_grace(&self) -> Duration {
        Duration::from_secs(self.cancel_grace_secs)
    }
}

/// Find an executable the way a shell would. Returns None if it is missing.
pub fn resolve_command(command: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if command.contains('/') {
        let path = PathBuf::from(command);
        return (path.is_absolute() && runnable(&path)).then_some(path);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(command))
        .find(|p| runnable(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(extra_agent: &str, chat: &str) -> String {
        format!(
            r#"
            [telegram]
            chat_id = {chat}
            owner_ids = [1]
            receiver = "claude"
            [agents.claude]
            command = "claude-agent-acp"
            protocol = "acp"
            bot_token_env = "CLAUDE_BOT_TOKEN"
            read_only_mode = "plan"
            write_mode = "default"
            {extra_agent}
            [projects.demo]
            path = "demo"
            "#
        )
    }

    fn parse(extra: &str, chat: &str) -> Result<Config> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        Config::parse(&sample(extra, chat), dir.path())
    }

    const CHAT: &str = "-1001234567890";

    #[test]
    fn defaults_match_the_plan() {
        let cfg = parse("", CHAT).unwrap();
        assert_eq!(cfg.service.max_active_turns, 4);
        assert_eq!(cfg.service.idle_timeout_secs, 300);
        assert_eq!((cfg.limits.max_turns, cfg.limits.max_minutes), (16, 30));
        assert_eq!(cfg.projects["demo"].mode, Mode::Auto);
        assert!(!cfg.projects["demo"].writable);
    }

    #[test]
    fn the_example_file_is_valid() {
        let text = include_str!("../config.example.toml").replace("/srv/projects/demo", "demo");
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        let cfg = Config::parse(&text, dir.path()).unwrap();
        assert_eq!(cfg.agents.len(), 4);
    }

    #[test]
    fn rooms_have_to_be_places_of_their_own() {
        let check = |rooms: &str| parse(&format!("about = \"reviews\"\n{rooms}"), CHAT);
        let cfg = check("[telegram.inner]\nchat_id = -1009\n").expect_err("not a supergroup");
        assert!(format!("{cfg:#}").contains("telegram.inner.chat_id"));

        let cfg = check(&format!(
            "[telegram.inner]\nchat_id = {CHAT}\ntopic_id = 4\n[telegram.reports]\nchat_id = -1009999999999\n"
        ))
        .unwrap();
        let reports = cfg.telegram.reports.as_ref().unwrap();
        assert_eq!((reports.schedule.as_str(), reports.agent.as_deref()), ("0 */4 * * *", None));
        assert!(cfg.telegram.is_display(Place { chat_id: CHAT.parse().unwrap(), topic_id: Some(4) }));
        assert!(!cfg.telegram.is_display(Place { chat_id: CHAT.parse().unwrap(), topic_id: None }));

        for (rooms, want) in [
            (format!("[telegram.inner]\nchat_id = {CHAT}\n"), "is the main chat"),
            ("[telegram.reports]\nchat_id = -1009999999999\nschedule = \"daily\"\n".into(), "schedule"),
            ("[telegram.reports]\nchat_id = -1009999999999\nagent = \"gpt\"\n".into(), "not configured"),
        ] {
            let error = format!("{:#}", check(&rooms).unwrap_err());
            assert!(error.contains(want), "{rooms}: {error}");
        }
    }

    #[test]
    fn unsafe_settings_are_refused() {
        let cases = [
            ("args = [\"--dangerously-skip-permissions\"]", "permission checks"),
            ("args = [\"--yolo=true\"]", "permission checks"),
            ("env_pass = [\"CLAUDE_BOT_TOKEN\"]", "bot token"),
            ("typo = 1", "unknown field"),
        ];
        for (extra, want) in cases {
            let err = format!("{:#}", parse(extra, CHAT).unwrap_err());
            assert!(err.contains(want), "{extra}: {err}");
        }
        assert!(parse("", "-42").is_err(), "basic groups are refused");
    }

    #[test]
    fn opencode_has_to_ask_first() {
        let check = |env: &str| {
            let agent = "command = \"/opt/opencode\"\nprotocol = \"acp\"\nbot_token_env = \"O\"";
            parse(&format!("[agents.opencode]\n{agent}\n[agents.opencode.env]\n{env}"), CHAT)
        };
        let content = |permission: &str| format!("OPENCODE_CONFIG_CONTENT = '{{\"permission\":{permission}}}'\n");
        let (asks, off) = (content(r#"{"*":"ask"}"#), "OPENCODE_DISABLE_PROJECT_CONFIG = \"1\"\n");
        check(&format!("{asks}{off}")).unwrap();
        for env in [
            String::new(),
            // What version 1 needed and version 2 ignores.
            format!("OPENCODE_PERMISSION = '{{\"*\":\"ask\"}}'\n{off}"),
            asks.clone(),
            format!("{asks}OPENCODE_DISABLE_PROJECT_CONFIG = \"0\"\n"),
            format!("{}{off}", content(r#"{"*":"allow"}"#)),
            format!("{}{off}", content(r#"{"bash":"ask"}"#)),
            format!("OPENCODE_CONFIG_CONTENT = 'not json'\n{off}"),
        ] {
            let error = check(&env).expect_err(&env).to_string();
            assert!(error.contains("OpenCode allows every tool"), "{env}: {error}");
        }
    }

    #[test]
    fn commands_resolve_only_to_executables() {
        assert!(resolve_command("sh").is_some());
        assert!(resolve_command("/etc/hosts").is_none());
        assert!(resolve_command("no-such-agent-binary").is_none());
        assert!(resolve_command("./relative").is_none());
    }
}
