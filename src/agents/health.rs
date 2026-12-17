//! Which agents can be used right now. Learned from what really happened, not
//! from test prompts, and forgotten at a restart.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{ErrorKind, TurnError};
use crate::config::{self, Config};
use crate::domain::{Agent, now_ms};

/// Nobody tells us when a limit has ended or somebody has signed in. We look
/// again after this.
const LONG_PAUSE_MS: i64 = 15 * 60_000;
const TROUBLE_PAUSE_MS: i64 = 5 * 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Ready,
    Disabled,
    NotInstalled(String),
    /// We look again later, or at once when the owner says it is done.
    NeedsLogin {
        until_ms: i64,
    },
    /// It has reached a usage limit.
    Limited {
        until_ms: i64,
    },
    Failing {
        until_ms: i64,
        why: String,
    },
}

#[derive(Debug, Default)]
pub struct Health(Mutex<BTreeMap<Agent, State>>);

impl Health {
    /// Look which programs are installed. Nothing is started.
    pub fn probe(cfg: &Config) -> Self {
        let health = Self::default();
        health.look(cfg);
        health
    }

    fn map(&self) -> MutexGuard<'_, BTreeMap<Agent, State>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notice programs that were installed or removed since the last look.
    pub fn look(&self, cfg: &Config) {
        let mut map = self.map();
        for agent in Agent::ALL {
            let Some(settings) = cfg.agents.get(agent).filter(|a| a.enabled) else {
                map.insert(*agent, State::Disabled);
                continue;
            };
            let command = settings.command(*agent);
            let state = map.entry(*agent).or_insert(State::Ready);
            match (config::resolve_command(command), &state) {
                (None, _) => *state = State::NotInstalled(command.to_owned()),
                (Some(_), State::NotInstalled(_)) => *state = State::Ready,
                (Some(_), _) => {}
            }
        }
    }

    pub fn state(&self, agent: Agent) -> State {
        let state = self.map().get(&agent).cloned().unwrap_or(State::Disabled);
        match state {
            State::NeedsLogin { until_ms } | State::Limited { until_ms } | State::Failing { until_ms, .. }
                if until_ms <= now_ms() =>
            {
                State::Ready
            }
            state => state,
        }
    }

    pub fn is_ready(&self, agent: Agent) -> bool {
        self.state(agent) == State::Ready
    }

    pub fn worked(&self, agent: Agent) {
        self.map().insert(agent, State::Ready);
    }

    pub fn failed(&self, agent: Agent, error: &TurnError) {
        let state = match error.kind {
            ErrorKind::NotInstalled => State::NotInstalled(error.message.clone()),
            ErrorKind::Auth => State::NeedsLogin { until_ms: now_ms() + LONG_PAUSE_MS },
            ErrorKind::RateLimit => State::Limited { until_ms: now_ms() + LONG_PAUSE_MS },
            ErrorKind::Start | ErrorKind::Crashed | ErrorKind::Timeout | ErrorKind::Unsupported => {
                State::Failing { until_ms: now_ms() + TROUBLE_PAUSE_MS, why: error.to_string() }
            }
            // Says nothing about the next turn.
            ErrorKind::Cancelled | ErrorKind::Agent => return,
        };
        self.map().insert(agent, state);
    }

    /// The owner says it has been dealt with. A usage limit is not lifted by
    /// saying so.
    pub fn forget_trouble(&self) {
        for state in self.map().values_mut() {
            if matches!(state, State::NeedsLogin { .. } | State::Failing { .. }) {
                *state = State::Ready;
            }
        }
    }

    /// One line for people.
    pub fn describe(&self, agent: Agent) -> String {
        let minutes = |until: i64| (until - now_ms()).max(0) / 60_000 + 1;
        match self.state(agent) {
            State::Ready => "ready".into(),
            State::Disabled => "switched off in the configuration".into(),
            State::NotInstalled(command) => format!("not installed ({command})"),
            State::NeedsLogin { until_ms } => {
                format!(
                    "needs you to sign in on the host: {}; next try in {} min",
                    login_hint(agent),
                    minutes(until_ms)
                )
            }
            State::Limited { until_ms } => format!("usage limit reached, next try in {} min", minutes(until_ms)),
            State::Failing { until_ms, why } => format!("{why}; next try in {} min", minutes(until_ms)),
        }
    }
}

/// How to sign in, always on the host and never through Telegram.
pub fn login_hint(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "run `claude-agent-acp --cli auth login --claudeai`",
        Agent::Codex => "run `codex login`",
        Agent::OpenCode => "run `opencode auth login`",
        Agent::Agy => "run `agy login`",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trouble_is_remembered_and_a_limit_cannot_be_waved_away() {
        let dir = tempfile::tempdir().unwrap();
        let health = Health::probe(&config::sample(dir.path(), ""));
        assert!(Agent::ALL.iter().all(|a| health.is_ready(*a)));
        health.failed(Agent::Claude, &TurnError::new(ErrorKind::RateLimit, ""));
        health.failed(Agent::Codex, &TurnError::new(ErrorKind::Auth, ""));
        health.failed(Agent::Agy, &TurnError::new(ErrorKind::Agent, "refused"));
        assert!(health.is_ready(Agent::Agy));
        health.forget_trouble();
        assert!(health.is_ready(Agent::Codex) && !health.is_ready(Agent::Claude));
        assert!(health.describe(Agent::Claude).contains("usage limit"));
        health.worked(Agent::Claude);
        assert!(health.is_ready(Agent::Claude));
    }

    #[test]
    fn a_missing_program_is_noticed_when_it_appears() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config::sample(dir.path(), "");
        let program = dir.path().join("claude");
        cfg.agents.get_mut(&Agent::Claude).unwrap().command = Some(program.display().to_string());
        let health = Health::probe(&cfg);
        assert!(matches!(health.state(Agent::Claude), State::NotInstalled(_)));
        std::fs::copy("/bin/cat", &program).unwrap();
        health.look(&cfg);
        assert!(health.is_ready(Agent::Claude));
    }
}
