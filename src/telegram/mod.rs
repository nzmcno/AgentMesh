//! The one Telegram bot: what comes in and from whom, and what goes out.

mod receive;
mod send;

pub use receive::{Accepted, accept, receive};
pub use send::{send_direct, send_outbox};

use anyhow::{Context, Result, bail};
use std::time::Duration;
use teloxide_core::requests::Requester;
use teloxide_core::types::{ChatFullInfoKind, ChatFullInfoPublicKind, ChatId, ChatMemberKind};
use teloxide_core::{ApiError, Bot, RequestError};

use crate::config::Config;
use crate::redact::{redact, register};

/// Our bot, known to Telegram.
#[derive(Clone)]
pub struct Controller {
    bot: Bot,
    pub id: i64,
    pub username: String,
    /// Without it the bot misses messages that do not name it, unless it is an
    /// administrator of the group.
    reads_all: bool,
}

impl Controller {
    /// Take the token from the environment and check it with `getMe`.
    pub async fn connect(cfg: &Config) -> Result<Self> {
        let name = &cfg.telegram.bot_token_env;
        let token = std::env::var(name).ok().filter(|t| !t.trim().is_empty());
        let token = token.with_context(|| format!("{name} is not set; it holds the token of the bot"))?;
        register(token.trim());
        let mut bot = Bot::new(token.trim());
        if let Some(url) = &cfg.telegram.api_url {
            bot = bot.set_api_url(url.parse().context("telegram.api_url is not a URL")?);
        }
        let me = match bot.get_me().await {
            Ok(me) => me,
            Err(RequestError::Api(ApiError::InvalidToken)) => bail!("Telegram does not accept the token in {name}"),
            Err(e) => bail!("cannot reach Telegram: {}", redact(&e.to_string())),
        };
        let id = i64::try_from(me.id.0).context("the id of the bot is out of range")?;
        Ok(Self { id, username: me.username().to_owned(), reads_all: me.can_read_all_group_messages, bot })
    }

    /// What is wrong with the groups, in words for the owner.
    pub async fn check_groups(&self, cfg: &Config) -> Vec<String> {
        let mut problems = vec![];
        for id in &cfg.telegram.allowed_chat_ids {
            match self.check_group(ChatId(*id)).await {
                Ok(found) => problems.extend(found.into_iter().map(|p| format!("group {id}: {p}"))),
                Err(e) => problems.push(format!("group {id}: {}", redact(&e.to_string()))),
            }
        }
        problems
    }

    async fn check_group(&self, id: ChatId) -> Result<Vec<String>, RequestError> {
        let mut problems = vec![];
        let chat = self.bot.get_chat(id).await?;
        let is_forum = matches!(
            &chat.kind,
            ChatFullInfoKind::Public(public)
                if matches!(&public.kind, ChatFullInfoPublicKind::Supergroup(group) if group.is_forum)
        );
        if !is_forum {
            problems.push("topics are off. Turn them on in the settings of the group".into());
        }
        if chat.username().is_some() {
            problems.push("it is public, so everybody can read what the agents write".into());
        }
        let me = self.bot.get_me().await?;
        let member = self.bot.get_chat_member(id, me.user.id).await?;
        let may_manage = match &member.kind {
            ChatMemberKind::Owner(_) => true,
            ChatMemberKind::Administrator(rights) => rights.can_manage_topics,
            _ => false,
        };
        if !may_manage {
            problems.push("the bot may not manage topics. Make it an administrator with that right".into());
        }
        if !self.reads_all && !member.is_privileged() {
            problems.push("the bot does not see ordinary messages. Make it an administrator".into());
        }
        Ok(problems)
    }
}

/// Wait before asking Telegram again after `failures` in a row.
fn pause_after(error: &RequestError, failures: u32) -> Duration {
    match error {
        RequestError::RetryAfter(s) => s.duration(),
        _ => Duration::from_secs(1 << failures.min(5)),
    }
}
