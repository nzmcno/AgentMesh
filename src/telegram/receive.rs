//! Long polling and the list of people who may say something.

use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use teloxide_core::payloads::GetUpdatesSetters;
use teloxide_core::requests::Requester;
use teloxide_core::types::{AllowedUpdate, Message, Update, UpdateKind, User};
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use super::{Controller, pause_after};
use crate::config::Config;
use crate::domain::Agent;
use crate::orchestration::coordinator::Control;
use crate::orchestration::{Engine, Env, Inbound, Press};
use crate::redact::redact;
use crate::storage::Store;

/// The HTTP client gives up after 17 seconds and ignores the polling timeout,
/// so a poll has to end well before that.
const POLL_SECS: u32 = 10;

#[derive(Debug)]
pub enum Accepted {
    Message(Inbound),
    Press(Press),
}

/// The only way in: text of an owner, in an allowed group. Everything else is
/// dropped before any other code sees it.
pub fn accept(cfg: &Config, bot_id: i64, update: Update) -> Option<Accepted> {
    let telegram = &cfg.telegram;
    let is_owner = |user: &User| !user.is_bot && telegram.owner_user_ids.contains(&user.id.0);
    let is_allowed = |chat: i64| telegram.allowed_chat_ids.contains(&chat);
    let update_id = i64::from(update.id.0);
    match update.kind {
        // Somebody who writes as the group or as a channel has no name we could
        // check, so `from` is then not the owner.
        UpdateKind::Message(m) => {
            if !is_allowed(m.chat.id.0) || !m.from.as_ref().is_some_and(is_owner) {
                return None;
            }
            let text = match (m.text(), m.caption()) {
                (Some(text), _) => text.to_owned(),
                (None, Some(caption)) => {
                    format!("{caption}\n\n(There was a file with this that nobody here can read.)")
                }
                (None, None) => return None,
            };
            Some(Accepted::Message(Inbound {
                update_id,
                user_id: m.from.as_ref().map(|u| u.id.0),
                chat_id: m.chat.id.0,
                // Replies carry a thread id in ordinary groups as well.
                thread_id: m.thread_id.filter(|_| m.is_topic_message).map(|t| t.0.0),
                message_id: m.id.0,
                forwarded: m.forward_origin().is_some() || m.via_bot.is_some(),
                topic_name: topic_name(&m, bot_id),
                reply_to: answered(&m, bot_id),
                // Everything from here on is stored and given to agents.
                text: redact(&text),
            }))
        }
        UpdateKind::CallbackQuery(q) => {
            let message = q.message.as_ref()?;
            if !is_allowed(message.chat().id.0) || !is_owner(&q.from) {
                return None;
            }
            Some(Accepted::Press(Press {
                update_id,
                query_id: q.id.0,
                user_id: q.from.id.0,
                chat_id: message.chat().id.0,
                message_id: message.id().0,
                data: q.data?,
            }))
        }
        UpdateKind::Error(_) => {
            tracing::warn!(update = update_id, "skipped an update this version cannot read");
            None
        }
        _ => None,
    }
}

/// A message in a topic refers to the one that created the topic. That tells us
/// which job it was made for, but only if our own bot made it.
fn topic_name(m: &Message, bot_id: i64) -> Option<String> {
    let first = m.reply_to_message().filter(|first| is_ours(first, bot_id))?;
    first.forum_topic_created().map(|topic| topic.name.clone())
}

/// The words of an agent that this message replies to. Only our own bot puts
/// the name of an agent above them.
fn answered(m: &Message, bot_id: i64) -> Option<(Agent, String)> {
    let text = m.reply_to_message().filter(|first| is_ours(first, bot_id))?.text()?;
    let (name, _) = text.strip_prefix('[')?.split_once(" • ")?;
    let agent = Agent::ALL.iter().find(|a| a.label() == name)?;
    Some((*agent, redact(text)))
}

fn is_ours(m: &Message, bot_id: i64) -> bool {
    m.from.as_ref().is_some_and(|u| i64::try_from(u.id.0) == Ok(bot_id))
}

/// Pause after an update that could not be stored, for example because the
/// disk is full.
const NOT_STORED: Duration = Duration::from_secs(2);

/// Poll until shutdown. Asking for an update tells Telegram to forget all
/// before it, so the offset moves only past what is stored.
pub async fn receive(
    controller: Controller,
    env: Arc<Env>,
    store: Store,
    control: mpsc::Sender<Control>,
    shutdown: CancellationToken,
) -> Result<()> {
    let bot_id = controller.id;
    // Without an offset Telegram sends whatever it still has. What we know
    // already is recognised by its number.
    let mut offset = 0;
    let mut failures = 0u32;
    loop {
        let request = controller
            .bot
            .get_updates()
            .offset(i32::try_from(offset).unwrap_or(0))
            .limit(50)
            .timeout(POLL_SECS)
            .allowed_updates([AllowedUpdate::Message, AllowedUpdate::CallbackQuery]);
        let updates = tokio::select! {
            () = shutdown.cancelled() => return Ok(()),
            result = request => result,
        };
        let updates = match updates {
            Ok(updates) => {
                failures = 0;
                // What was confirmed with it is gone now. After a quiet week the
                // numbers can begin anywhere, also below the last one.
                offset = 0;
                updates
            }
            Err(e) => {
                failures += 1;
                let pause: Duration = pause_after(&e, failures);
                tracing::warn!(retry_secs = pause.as_secs(), error = %redact(&e.to_string()), "polling failed");
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = sleep(pause) => continue,
                }
            }
        };
        for update in updates {
            let id = i64::from(update.id.0);
            let (ack, stored) = oneshot::channel();
            let event = match accept(&env.cfg, bot_id, update) {
                Some(Accepted::Message(m)) => Some(Control::Message(m, ack)),
                Some(Accepted::Press(p)) => Some(Control::Press(p, ack)),
                None => None,
            };
            let is_stored = match event {
                Some(event) => {
                    if control.send(event).await.is_err() {
                        return Ok(()); // the service is ending
                    }
                    stored.await.is_ok()
                }
                None => {
                    let env = env.clone();
                    store.tx(move |c| Engine::new(c, &env, "").skip(id)).await.is_ok()
                }
            };
            if !is_stored {
                tracing::warn!(update = id, "an update was not stored, so it is fetched again");
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = sleep(NOT_STORED) => break,
                }
            }
            offset = id + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const CHAT: i64 = -1_001_234_567_890;

    fn cfg() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::sample(dir.path(), "");
        (dir, cfg)
    }

    /// `Update` only parses from text, as it arrives from Telegram.
    fn parse(update: &Value) -> Update {
        serde_json::from_str(&update.to_string()).unwrap()
    }

    fn user(id: u64, is_bot: bool) -> Value {
        json!({ "id": id, "is_bot": is_bot, "first_name": "Owner" })
    }

    fn message(from: &Value, chat: i64, extra: &Value) -> Update {
        let mut m = json!({
            "message_id": 5, "date": 1, "text": "hi", "from": from,
            "chat": { "id": chat, "type": "supergroup", "title": "t" },
        });
        m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        parse(&json!({ "update_id": 1, "message": m }))
    }

    fn press(from: &Value, chat: i64) -> Update {
        let chat = json!({ "id": chat, "type": "supergroup", "title": "t" });
        parse(&json!({ "update_id": 1, "callback_query": {
            "id": "q", "from": from, "chat_instance": "x", "data": "a:1:y",
            "message": { "message_id": 9, "date": 1, "text": "ask", "chat": chat },
        }}))
    }

    fn inbound(extra: &Value) -> Inbound {
        let (_dir, cfg) = cfg();
        match accept(&cfg, 99, message(&user(7, false), CHAT, extra)) {
            Some(Accepted::Message(m)) => m,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_owners_in_an_allowed_group_get_through() {
        let (_dir, cfg) = cfg();
        let ok = |u| accept(&cfg, 99, u).is_some();
        let nothing = json!({});
        assert!(ok(message(&user(7, false), CHAT, &nothing)));
        assert!(!ok(message(&user(8, false), CHAT, &nothing)), "stranger");
        assert!(!ok(message(&user(7, true), CHAT, &nothing)), "bot");
        assert!(!ok(message(&user(7, false), CHAT - 1, &nothing)), "other group");
        let as_group = json!({ "sender_chat": { "id": CHAT, "type": "supergroup", "title": "t" } });
        assert!(!ok(message(&user(1_087_968_824, true), CHAT, &as_group)), "anonymous administrator");
        assert!(ok(press(&user(7, false), CHAT)));
        assert!(!ok(press(&user(8, false), CHAT)), "a stranger taps a button");
        assert!(!ok(press(&user(7, false), CHAT - 1)));
    }

    #[test]
    fn a_thread_id_is_a_topic_only_in_forums() {
        assert_eq!(inbound(&json!({ "message_thread_id": 12 })).thread_id, None);
        let in_topic = json!({ "message_thread_id": 12, "is_topic_message": true });
        assert_eq!(inbound(&in_topic).thread_id, Some(12));
    }

    #[test]
    fn the_name_of_a_topic_counts_only_if_our_bot_gave_it() {
        let name = |by: u64| {
            let first = json!({
                "message_id": 12, "date": 1, "from": user(by, by == 99), "message_thread_id": 12,
                "is_topic_message": true,
                "chat": { "id": CHAT, "type": "supergroup", "title": "t" },
                "forum_topic_created": { "name": "J-00004 | Fix it", "icon_color": 7_322_096 },
            });
            let extra = json!({ "message_thread_id": 12, "is_topic_message": true, "reply_to_message": first });
            inbound(&extra).topic_name
        };
        assert_eq!(name(99).as_deref(), Some("J-00004 | Fix it"));
        assert_eq!(name(98), None);
    }

    #[test]
    fn a_reply_names_the_agent_only_if_our_bot_wrote_it() {
        let to = |by: u64, text: &str| {
            let chat = json!({ "id": CHAT, "type": "supergroup", "title": "t" });
            let first = json!({ "message_id": 12, "date": 1, "from": user(by, by == 99), "chat": chat, "text": text });
            inbound(&json!({ "reply_to_message": first })).reply_to.map(|(agent, _)| agent)
        };
        assert_eq!(to(99, "[Codex • Plan reviewer]\nFine."), Some(Agent::Codex));
        assert_eq!(to(99, "[OpenCode • Lead] (2)\nmore"), Some(Agent::OpenCode));
        assert_eq!(to(98, "[Codex • Plan reviewer]\nFine."), None, "somebody else wrote that");
        for other in ["⚙️ Paused.", "[Nobody • Lead]\nx", "[Codex] x", "plain"] {
            assert_eq!(to(99, other), None, "{other}");
        }
    }
}
