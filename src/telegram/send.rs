//! Everything that is posted. Each post is stored first and then sent by one
//! loop, in order. Telegram has no key that would keep a repeated request from
//! counting twice: a message may appear twice after a lost answer, a topic is
//! never created again without asking.

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use teloxide_core::payloads::{AnswerCallbackQuerySetters, SendChatActionSetters, SendMessageSetters};
use teloxide_core::requests::Requester;
use teloxide_core::types::{
    CallbackQueryId, ChatAction, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ThreadId,
};
use teloxide_core::{ApiError, RequestError};
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::{Controller, pause_after};
use crate::domain::{millis, now_ms};
use crate::orchestration::coordinator::Control;
use crate::orchestration::{Direct, Engine, Env};
use crate::redact::redact;
use crate::storage::Store;
use crate::storage::outbox::{self, Kind, Post};

/// Telegram's limit, in UTF-16 code units.
const MAX_MESSAGE: usize = 4096;
/// Enough for `policy::MAX_SHOWN`, also if every part is only half full.
const MAX_PARTS: usize = 7;
/// Attempts after answers that got lost.
const MAX_ATTEMPTS: i64 = 4;

#[derive(Debug)]
enum Outcome {
    /// The message, or for a new topic its thread.
    Sent(Option<i32>),
    /// Certainly not done. Nothing else is sent during the pause.
    Later(Duration),
    Refused(String),
    /// The topic does not exist any more, or we may not write there.
    NoTopic(String),
    /// Nobody knows whether it was done.
    Unclear(String),
}

/// Send what is stored until shutdown.
pub async fn send_outbox(
    controller: Controller,
    env: Arc<Env>,
    store: Store,
    control: mpsc::Sender<Control>,
    mut wake: watch::Receiver<()>,
    shutdown: CancellationToken,
) -> Result<()> {
    while !shutdown.is_cancelled() {
        let post = store
            .tx(|c| {
                let post = outbox::next(c, now_ms())?;
                if let Some(post) = &post {
                    outbox::sending(c, post.id)?;
                }
                Ok(post)
            })
            .await?;
        let Some(post) = post else {
            tokio::select! {
                () = shutdown.cancelled() => {}
                Ok(()) = wake.changed() => {}
                () = sleep(Duration::from_secs(1)) => {}
            }
            continue;
        };
        let outcome = controller.send(&post, &shutdown).await;
        let pause = match &outcome {
            Outcome::Later(pause) => *pause,
            _ => Duration::ZERO,
        };
        let engine_env = env.clone();
        let effects = store
            .tx(move |c| {
                let mut engine = Engine::new(c, &engine_env, "");
                record(c, &mut engine, &post, outcome)?;
                Ok(engine.effects)
            })
            .await?;
        // Also without effects: a job may go on now that it has its topic.
        if control.send(Control::Effects(effects)).await.is_err() {
            return Ok(());
        }
        tokio::select! {
            () = shutdown.cancelled() => {}
            () = sleep(pause) => {}
        }
    }
    Ok(())
}

/// Store how it ended, and what that means for the job.
fn record(c: &rusqlite::Connection, engine: &mut Engine<'_>, post: &Post, outcome: Outcome) -> Result<()> {
    let is_topic = post.kind == Kind::CreateTopic;
    match (outcome, post.job) {
        (Outcome::Sent(id), Some(job)) if is_topic => {
            outbox::sent(c, post.id, None)?;
            id.map_or(Ok(()), |thread| engine.topic_created(job, thread))
        }
        (Outcome::Sent(id), _) => outbox::sent(c, post.id, id),
        (Outcome::Later(pause), _) => outbox::later(c, post.id, now_ms() + millis(pause), "not now"),
        (Outcome::NoTopic(why), Some(job)) if !is_topic => {
            tracing::warn!(%job, why, "a topic is gone");
            engine.no_topic(job, post, &why)
        }
        (Outcome::Unclear(why), Some(job)) if is_topic => {
            tracing::warn!(%job, why, "a topic may or may not exist");
            outbox::uncertain(c, post.id, &why)?;
            engine.topic_unknown(job)
        }
        (Outcome::Unclear(why), _) if post.attempts < MAX_ATTEMPTS => {
            outbox::later(c, post.id, now_ms() + (2_000 << post.attempts), &why)
        }
        (Outcome::Refused(why) | Outcome::NoTopic(why) | Outcome::Unclear(why), job) => {
            tracing::error!(post = post.id, error = why, "Telegram refused a post");
            outbox::refused(c, post.id, &why)?;
            match job.filter(|_| is_topic) {
                Some(job) => engine.topic_refused(job, &why),
                None => Ok(()),
            }
        }
    }
}

fn outcome_of(e: &RequestError) -> Outcome {
    let text = redact(&e.to_string());
    let lower = text.to_lowercase();
    match e {
        RequestError::RetryAfter(_) => Outcome::Later(pause_after(e, 0)),
        RequestError::Network(inner) if inner.is_connect() => Outcome::Later(Duration::from_secs(5)),
        RequestError::Api(ApiError::MessageNotModified) => Outcome::Sent(None),
        // The same for topics, which the library has no name for.
        RequestError::Api(_) if lower.contains("not_modified") => Outcome::Sent(None),
        RequestError::Api(_) if ["thread not found", "topic_"].iter().any(|w| lower.contains(w)) => {
            Outcome::NoTopic(text)
        }
        RequestError::Api(_) | RequestError::MigrateToChatId(_) => Outcome::Refused(text),
        _ => Outcome::Unclear(text),
    }
}

impl Controller {
    async fn send(&self, post: &Post, shutdown: &CancellationToken) -> Outcome {
        let chat = ChatId(post.chat_id);
        let topic = post.thread_id.map(|id| ThreadId(MessageId(id)));
        let result = match (post.kind, topic) {
            (Kind::Message, _) => return self.send_message(post, chat, topic, shutdown).await,
            (Kind::CreateTopic, _) => {
                self.bot.create_forum_topic(chat, redact(&post.body)).await.map(|t| Some(t.thread_id.0.0))
            }
            (Kind::CloseTopic, Some(topic)) => self.bot.close_forum_topic(chat, topic).await.map(|_| None),
            (Kind::ReopenTopic, Some(topic)) => self.bot.reopen_forum_topic(chat, topic).await.map(|_| None),
            (Kind::CloseTopic | Kind::ReopenTopic, None) => Ok(None),
        };
        result.map_or_else(|e| outcome_of(&e), Outcome::Sent)
    }

    async fn send_message(
        &self,
        post: &Post,
        chat: ChatId,
        topic: Option<ThreadId>,
        shutdown: &CancellationToken,
    ) -> Outcome {
        let parts = split(&redact(&post.body));
        let mut last = None;
        for (i, part) in parts.iter().enumerate() {
            loop {
                let mut request = self.bot.send_message(chat, part).disable_notification(post.silent);
                if let Some(topic) = topic {
                    request = request.message_thread_id(topic);
                }
                // Below everything that is asked about.
                if i + 1 == parts.len() && !post.buttons.is_empty() {
                    let button = |b: &outbox::Button| InlineKeyboardButton::callback(b.text.clone(), b.data.clone());
                    let rows = post.buttons.chunks(2).map(|row| row.iter().map(button).collect::<Vec<_>>());
                    request = request.reply_markup(InlineKeyboardMarkup::new(rows));
                }
                match request.await.map_err(|e| outcome_of(&e)) {
                    Ok(message) => {
                        last = Some(message.id.0);
                        break;
                    }
                    // Keep the parts of one message together. After a stop it
                    // is sent again from its beginning.
                    Err(Outcome::Later(pause)) if i > 0 => tokio::select! {
                        () = shutdown.cancelled() => return Outcome::Later(Duration::ZERO),
                        () = sleep(pause) => {}
                    },
                    Err(outcome) => return outcome,
                }
            }
        }
        Outcome::Sent(last)
    }
}

/// Who speaks, if the text begins with a label such as `[Claude • Lead]`.
fn label(text: &str) -> &str {
    let line = text.lines().next().unwrap_or_default();
    if line.len() <= 80 && line.starts_with('[') && line.ends_with(']') { line } else { "" }
}

/// Where the first `units` of a text end.
fn end_of(text: &str, mut units: usize) -> usize {
    let too_much = |(_, c): &(usize, char)| match units.checked_sub(c.len_utf16()) {
        Some(left) => {
            units = left;
            false
        }
        None => true,
    };
    text.char_indices().find(too_much).map_or(text.len(), |(at, _)| at)
}

/// Cut into messages Telegram accepts, preferably between lines or words. Every
/// one after the first says whose text goes on there: an agent could otherwise
/// write something that looks like a message of ours at the place of the cut.
fn split(text: &str) -> Vec<String> {
    let mut parts: Vec<String> = vec![];
    let mut rest = text.trim();
    let label = label(rest);
    while !rest.is_empty() {
        let head = if parts.is_empty() {
            String::new()
        } else {
            format!("{label} ({})\n", parts.len() + 1).trim_start().to_owned()
        };
        if parts.len() == MAX_PARTS {
            let left = rest.chars().count();
            parts.push(format!("{head}[{left} more characters not shown]"));
            break;
        }
        let room = MAX_MESSAGE - head.encode_utf16().count();
        let fits = end_of(rest, room);
        let mut cut = fits;
        if fits < rest.len() {
            let (most, half) = (&rest[..fits], end_of(rest, room / 2));
            cut = [most.rfind('\n'), most.rfind(' ')].into_iter().flatten().find(|at| *at >= half).unwrap_or(fits);
        }
        parts.push(format!("{head}{}", rest[..cut].trim_end()));
        rest = rest[cut..].trim_start_matches(['\n', ' ']);
    }
    parts
}

/// Small calls whose failure does not matter beyond a log line.
pub async fn send_direct(controller: Controller, mut calls: mpsc::Receiver<Direct>, shutdown: CancellationToken) {
    let bot = controller.bot;
    loop {
        let call = tokio::select! {
            () = shutdown.cancelled() => return,
            call = calls.recv() => match call { Some(call) => call, None => return },
        };
        let result = match call {
            Direct::Typing { chat_id, thread_id } => {
                let mut request = bot.send_chat_action(ChatId(chat_id), ChatAction::Typing);
                if let Some(topic) = thread_id {
                    request = request.message_thread_id(ThreadId(MessageId(topic)));
                }
                request.await.map(|_| ())
            }
            Direct::AnswerPress { query_id, text } => {
                bot.answer_callback_query(CallbackQueryId(query_id)).text(redact(&text)).await.map(|_| ())
            }
            Direct::Settle { chat_id, message_id, text } => {
                // The buttons are below the last part.
                let text = split(&redact(&text)).pop().unwrap_or_default();
                bot.edit_message_text(ChatId(chat_id), MessageId(message_id), text).await.map(|_| ())
            }
        };
        if let Err(e) = result {
            tracing::debug!(error = %redact(&e.to_string()), "a minor Telegram call failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All parts again as one text.
    fn joined(parts: &[String]) -> String {
        let cut = |(i, part): (usize, &String)| match i {
            0 => part.clone(),
            _ => part.split_once(&format!("({})\n", i + 1)).unwrap().1.to_owned(),
        };
        parts.iter().enumerate().map(cut).collect()
    }

    #[test]
    fn every_part_says_who_speaks() {
        let parts = split(&format!("[Claude • Lead]\n{}⚙️ Merged.", "words and ".repeat(900)));
        assert!(parts.len() == 3 && parts[1].starts_with("[Claude • Lead] (2)\nw"));
        assert!(parts[2].starts_with("[Claude • Lead] (3)\n"));
        let parts = split(&"[not a label] ".repeat(500));
        assert!(parts[1].starts_with("(2)\n"));
    }

    proptest::proptest! {
        #[test]
        fn splitting_keeps_every_word_and_the_limit(text in "[a-zé😀 \n]{0,9000}") {
            let parts = split(&text);
            proptest::prop_assert!(parts.iter().all(|p| !p.is_empty() && p.encode_utf16().count() <= MAX_MESSAGE));
            let letters = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            proptest::prop_assert_eq!(letters(&joined(&parts)), letters(&text));
        }
    }

    #[test]
    fn long_texts_are_split_within_the_limit() {
        let units = |s: &str| s.encode_utf16().count();
        assert_eq!(split("  short "), ["short"]);
        assert!(split("   ").is_empty());

        let text = "a line of words\n".repeat(600);
        let parts = split(&text);
        assert!(parts.len() >= 3 && parts.iter().all(|p| units(p) <= MAX_MESSAGE && p.ends_with("words")));

        // Emoji are two units each: counting characters would be wrong.
        let parts = split(&"😀".repeat(3000));
        assert!(parts.iter().all(|p| units(p) <= MAX_MESSAGE));
        assert_eq!(joined(&parts).chars().count(), 3000);

        // What an owner decides about is never cut, however badly it breaks.
        for paragraph in [format!("{}\n", "x".repeat(2_048)), format!("{}\n{}", "語".repeat(1_100), "x".repeat(3_100))]
        {
            let worst: String = paragraph.repeat(9).chars().take(crate::policy::MAX_SHOWN).collect();
            let parts = split(&format!("[Claude • Lead]\nJ-00001 plan:v1\n\n{worst}"));
            assert!(parts.len() <= MAX_PARTS, "{:?}", parts.iter().map(|p| units(p)).collect::<Vec<_>>());
        }

        let parts = split(&"x".repeat(50_000));
        assert_eq!(parts.len(), MAX_PARTS + 1);
        assert!(parts.last().unwrap().contains("more characters"));
    }

    #[test]
    fn errors_are_told_apart() {
        let api = |text: &str| outcome_of(&RequestError::Api(ApiError::Unknown(text.into())));
        assert!(matches!(api("Bad Request: message thread not found"), Outcome::NoTopic(_)));
        assert!(matches!(api("Bad Request: TOPIC_DELETED"), Outcome::NoTopic(_)));
        assert!(matches!(api("Bad Request: TOPIC_NOT_MODIFIED"), Outcome::Sent(None)));
        assert!(matches!(api("Forbidden: bot was kicked"), Outcome::Refused(_)));
    }
}
