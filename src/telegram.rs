//! Telegram in and out: long polling, the sender allowlist, and an outbox that
//! posts each message through the right bot.

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use teloxide_core::payloads::{
    AnswerCallbackQuerySetters, GetUpdatesSetters, SendChatActionSetters, SendMessageSetters,
};
use teloxide_core::requests::Requester;
use teloxide_core::types::{
    AllowedUpdate, CallbackQueryId, ChatAction, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId,
    ThreadId, Update, UpdateKind,
};
use teloxide_core::{ApiError, Bot, RequestError};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Place};
use crate::coordinator::{Control, Direct, Press, StopSwitch, button, is_stop_command};
use crate::flow::Inbound;
use crate::model::{COORDINATOR, DeliveryState, Kind, OWNER, Room, millis};
use crate::redact::{redact, register};
use crate::store::{self, Post, Store};

/// teloxide's HTTP client gives up after 17 seconds and ignores the polling
/// timeout, so a poll has to end well before that.
const POLL_SECS: u32 = 10;
/// Telegram's limit, in UTF-16 code units.
const MAX_MESSAGE: usize = 4096;
const MAX_PARTS: usize = 5;

pub struct Bots {
    bots: BTreeMap<String, Bot>,
    receiver: String,
    /// Lower-case user name to agent.
    pub usernames: HashMap<String, String>,
}

impl Bots {
    /// Read the tokens from the environment and check each with `getMe`.
    pub async fn connect(cfg: &Config) -> Result<Self> {
        let mut bots = BTreeMap::new();
        let mut usernames = HashMap::new();
        // The receiver is needed even if its agent is switched off.
        for (name, agent) in cfg.agents.iter().filter(|(n, a)| a.enabled || **n == cfg.telegram.receiver) {
            let token = std::env::var(&agent.bot_token_env)
                .ok()
                .filter(|t| !t.trim().is_empty())
                .with_context(|| format!("{} is not set (bot token of {name})", agent.bot_token_env))?;
            register(token.trim());
            let mut bot = Bot::new(token.trim());
            if let Some(url) = &cfg.telegram.api_url {
                bot = bot.set_api_url(url.parse().context("telegram.api_url is not a URL")?);
            }
            let me = match bot.get_me().await {
                Ok(me) => me,
                Err(RequestError::Api(ApiError::InvalidToken)) => {
                    bail!("Telegram does not accept the token in {}", agent.bot_token_env)
                }
                Err(e) => bail!("cannot reach Telegram for {name}: {}", redact(&e.to_string())),
            };
            if *name == cfg.telegram.receiver && !me.can_read_all_group_messages {
                tracing::warn!(
                    "privacy mode is on for {}: unless it is a group administrator it will miss messages \
                     that do not name it. Turn privacy off in BotFather, then remove and re-add the bot.",
                    me.username()
                );
            }
            usernames.insert(me.username().to_lowercase(), name.clone());
            bots.insert(name.clone(), bot);
        }
        Ok(Self { bots, receiver: cfg.telegram.receiver.clone(), usernames })
    }

    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.bots.keys()
    }

    fn get(&self, name: &str) -> &Bot {
        self.bots.get(name).unwrap_or(&self.bots[&self.receiver])
    }
}

// ---- receiving -----------------------------------------------------------------

#[derive(Debug)]
pub enum Accepted {
    Message(Inbound),
    Press(Press),
}

/// The only way in: text from an owner, in the configured group and not in a
/// room that only shows things. Everything else is dropped before any other
/// code sees it.
pub fn accept(cfg: &Config, bot: &str, update: Update) -> Option<Accepted> {
    let is_owner = |user: &teloxide_core::types::User| !user.is_bot && cfg.telegram.owner_ids.contains(&user.id.0);
    match update.kind {
        UpdateKind::Message(m) => {
            if m.chat.id.0 != cfg.telegram.chat_id || !m.from.as_ref().is_some_and(is_owner) {
                return None;
            }
            // Replies carry a thread id in ordinary groups as well.
            let topic_id = m.thread_id.filter(|_| m.is_topic_message).map(|t| t.0.0);
            if cfg.telegram.is_display(Place { chat_id: m.chat.id.0, topic_id }) {
                return None;
            }
            Some(Accepted::Message(Inbound {
                chat_id: m.chat.id.0,
                topic_id,
                message_id: m.id.0,
                reply_to: m.reply_to_message().map(|r| r.id.0),
                forwarded: m.forward_origin().is_some() || m.via_bot.is_some(),
                text: m.text()?.to_owned(),
            }))
        }
        UpdateKind::CallbackQuery(q) => {
            let message = q.message.as_ref()?;
            if message.chat().id.0 != cfg.telegram.chat_id || !is_owner(&q.from) {
                return None;
            }
            Some(Accepted::Press(Press {
                bot: bot.to_owned(),
                query_id: q.id.0,
                user_id: q.from.id.0,
                chat_id: message.chat().id.0,
                tg_message_id: message.id().0,
                data: q.data?,
            }))
        }
        UpdateKind::Error(_) => {
            tracing::warn!(bot, update = update.id.0, "skipped an update this version cannot read");
            None
        }
        _ => None,
    }
}

/// Long-poll one bot until shutdown.
pub async fn receive(
    bots: Arc<Bots>,
    name: String,
    cfg: Arc<Config>,
    store: Store,
    stop: StopSwitch,
    control: mpsc::Sender<Control>,
    shutdown: CancellationToken,
) -> Result<()> {
    let bot = bots.get(&name);
    let key = name.clone();
    let mut offset = store.tx(move |c| store::offset(c, &key)).await?;
    let mut failures = 0u32;
    loop {
        let request = bot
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
                updates
            }
            Err(e) => {
                failures += 1;
                let pause = match &e {
                    RequestError::RetryAfter(s) => s.duration(),
                    _ => Duration::from_secs(1 << failures.min(5)),
                };
                tracing::warn!(bot = %name, retry_secs = pause.as_secs(), error = %redact(&e.to_string()), "polling failed");
                tokio::select! {
                    () = shutdown.cancelled() => return Ok(()),
                    () = sleep(pause) => continue,
                }
            }
        };
        // Everything in the batch that stops work does so before anything in it
        // waits for the coordinator or the database.
        let accepted: Vec<(i64, Option<Accepted>)> =
            updates.into_iter().map(|u| (i64::from(u.id.0), accept(&cfg, &name, u))).collect();
        for (_, item) in &accepted {
            if let Some(Accepted::Message(m)) = item
                && is_stop_command(m, &bots.usernames)
            {
                stop.halt(&store::conversation_id(m.chat_id, m.topic_id));
            }
        }
        for (id, item) in accepted {
            let (ack, done) = oneshot::channel();
            let event = match item {
                Some(Accepted::Message(m)) => Some(Control::Message(m, ack)),
                Some(Accepted::Press(p)) => Some(Control::Press(p, ack)),
                None => None,
            };
            if let Some(event) = event {
                // If this fails the service is ending; the update is fetched
                // again after the restart and recognised by its message id.
                if control.send(event).await.is_err() || done.await.is_err() {
                    return Ok(());
                }
            }
            offset = id + 1;
            let key = name.clone();
            store.tx(move |c| store::set_offset(c, &key, offset)).await?;
        }
    }
}

// ---- sending ---------------------------------------------------------------------

enum Outcome {
    Sent(Vec<i32>),
    /// Certainly not sent; try again after this pause.
    Later(Duration),
    Refused(String),
    /// Nobody knows. Never repeated, so a message is not posted twice.
    Unclear(String),
}

/// Post the stored messages of one room in order until shutdown. Each room has
/// its own sender, so a busy inner room does not hold up the main one. `fixed`
/// is the place of a room that is not where the conversation is.
pub async fn send_outbox(
    bots: Arc<Bots>,
    store: Store,
    room: Room,
    fixed: Option<Place>,
    mut wake: watch::Receiver<()>,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut cooling: HashMap<String, Instant> = HashMap::new();
    while !shutdown.is_cancelled() {
        cooling.retain(|_, until| *until > Instant::now());
        let waiting: Vec<String> = cooling.keys().cloned().collect();
        let post = store
            .tx(move |c| {
                let post = store::next_post(c, room, &waiting)?;
                if let Some(post) = &post {
                    store::set_delivery(c, post.delivery_id, DeliveryState::Active, None)?;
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
        let place = fixed.unwrap_or(Place { chat_id: post.chat_id, topic_id: post.topic_id });
        let outcome = send_post(bots.get(&post.bot), &post, place).await;
        if let Outcome::Later(pause) = &outcome {
            cooling.insert(post.bot.clone(), Instant::now() + *pause);
        }
        store
            .tx(move |c| match outcome {
                Outcome::Sent(ids) => {
                    for id in ids {
                        store::record_post(c, place.chat_id, id, &post.message_id)?;
                    }
                    store::set_delivery(c, post.delivery_id, DeliveryState::Done, None)
                }
                Outcome::Later(pause) => store::requeue(c, post.delivery_id, millis(pause), "rate limit"),
                Outcome::Refused(e) => {
                    tracing::error!(bot = %post.bot, error = %e, "Telegram refused a message");
                    store::set_delivery(c, post.delivery_id, DeliveryState::Failed, Some(&e))
                }
                Outcome::Unclear(e) => {
                    tracing::warn!(bot = %post.bot, error = %e, "a message may or may not have been posted");
                    store::set_delivery(c, post.delivery_id, DeliveryState::Uncertain, Some(&e))
                }
            })
            .await?;
    }
    Ok(())
}

async fn send_post(bot: &Bot, post: &Post, place: Place) -> Outcome {
    let mut sent = vec![];
    for part in split(&redact(&render(post))) {
        loop {
            let mut request = bot.send_message(ChatId(place.chat_id), &part);
            if post.room == Room::Inner {
                request = request.disable_notification(true); // there to be looked up
            }
            if let Some(topic) = place.topic_id {
                request = request.message_thread_id(ThreadId(MessageId(topic)));
            }
            if let Some((id, hash)) = &post.approval {
                request = request.reply_markup(InlineKeyboardMarkup::new([[
                    InlineKeyboardButton::callback("✅ Allow once", button(id, hash, true)),
                    InlineKeyboardButton::callback("❌ Deny", button(id, hash, false)),
                ]]));
            }
            let pause = match request.await {
                Ok(message) => {
                    sent.push(message.id.0);
                    break;
                }
                Err(RequestError::RetryAfter(s)) => s.duration(),
                Err(RequestError::Network(e)) if e.is_connect() => Duration::from_secs(5),
                Err(e @ (RequestError::Api(_) | RequestError::MigrateToChatId(_))) => {
                    return Outcome::Refused(redact(&e.to_string()));
                }
                Err(e) => return Outcome::Unclear(redact(&e.to_string())),
            };
            if sent.is_empty() {
                return Outcome::Later(pause);
            }
            sleep(pause).await; // keep the parts of one message together
        }
    }
    Outcome::Sent(sent)
}

pub fn render(post: &Post) -> String {
    let mut head = String::new();
    if post.room == Room::Inner {
        // The inner room shows every project and every part in one place.
        let part = post.subject.as_deref().filter(|s| s.starts_with("part "));
        head = part.map_or_else(|| format!("[{}] ", post.project), |part| format!("[{}, {part}] ", post.project));
    }
    let to: Vec<String> = post.recipients.iter().filter(|r| *r != OWNER).map(|r| format!("@{r}")).collect();
    match post.kind {
        Kind::ApprovalRequest => head.push_str("🔐 "),
        Kind::Question => head.push_str(&format!("→ {}", to.join(" "))),
        Kind::Delegation => head.push_str(&format!("→ {} (task)", to.join(" "))),
        Kind::Report => head.push_str("📋 Report"),
        Kind::User => head.push_str("⌨️ From your computer:"),
        Kind::Answer if post.room == Room::Inner && !to.is_empty() => head.push_str(&format!("→ {}", to.join(" "))),
        _ if post.sender == COORDINATOR => head.push_str("⚙️ "),
        _ => {}
    }
    // Who is meant goes above the text, a symbol in front of it.
    let gap = if head.is_empty() || head.ends_with(' ') { "" } else { "\n" };
    format!("{head}{gap}{}", post.body)
}

/// Cut into messages Telegram accepts, preferably between lines or words.
fn split(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut rest = text.trim();
    while !rest.is_empty() {
        if parts.len() == MAX_PARTS {
            let left = rest.chars().count();
            parts.push(format!("[{left} more characters not shown]"));
            break;
        }
        let mut units = 0;
        let fits = rest
            .char_indices()
            .find(|(_, c)| {
                units += c.len_utf16();
                units > MAX_MESSAGE
            })
            .map_or(rest.len(), |(at, _)| at);
        let mut cut = fits;
        if fits < rest.len() {
            let head = &rest[..fits];
            cut = [head.rfind('\n'), head.rfind(' ')].into_iter().flatten().find(|at| *at > fits / 2).unwrap_or(fits);
        }
        parts.push(rest[..cut].trim_end().to_owned());
        rest = rest[cut..].trim_start_matches(['\n', ' ']);
    }
    parts
}

/// Small calls whose failure does not matter beyond a log line.
pub async fn send_direct(bots: Arc<Bots>, mut calls: mpsc::Receiver<Direct>, shutdown: CancellationToken) {
    loop {
        let call = tokio::select! {
            () = shutdown.cancelled() => return,
            call = calls.recv() => match call { Some(call) => call, None => return },
        };
        let result = match call {
            Direct::Typing { bot, chat_id, topic_id } => {
                let mut request = bots.get(&bot).send_chat_action(ChatId(chat_id), ChatAction::Typing);
                if let Some(topic) = topic_id {
                    request = request.message_thread_id(ThreadId(MessageId(topic)));
                }
                request.await.map(|_| ())
            }
            Direct::AnswerPress { bot, query_id, text } => {
                bots.get(&bot).answer_callback_query(CallbackQueryId(query_id)).text(text).await.map(|_| ())
            }
            Direct::Settle { chat_id, tg_message_id, text } => {
                let text = redact(&format!("🔐 {text}"));
                let bot = bots.get(&bots.receiver);
                bot.edit_message_text(ChatId(chat_id), MessageId(tg_message_id), text).await.map(|_| ())
            }
        };
        if let Err(e) = result {
            tracing::debug!(error = %redact(&e.to_string()), "minor Telegram call failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const CHAT: i64 = -1001234567890;

    fn cfg() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        let text = format!(
            "[telegram]\nchat_id = {CHAT}\nowner_ids = [7]\nreceiver = \"codex\"\n\
             [agents.codex]\ncommand = \"codex\"\nprotocol = \"codex_app_server\"\nbot_token_env = \"T\"\n\
             [projects.demo]\npath = \"demo\"\n"
        );
        let cfg = Config::parse(&text, dir.path()).unwrap();
        (dir, cfg)
    }

    /// `Update` only parses from text, as it arrives from Telegram.
    fn parse(update: Value) -> Update {
        serde_json::from_str(&update.to_string()).unwrap()
    }

    fn user(id: u64, is_bot: bool) -> Value {
        json!({ "id": id, "is_bot": is_bot, "first_name": "Owner" })
    }

    fn message(from: Value, chat: i64, extra: Value) -> Update {
        let mut m = json!({
            "message_id": 5, "date": 1, "text": "hi", "from": from,
            "chat": { "id": chat, "type": "supergroup", "title": "t" },
        });
        m.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        parse(json!({ "update_id": 1, "message": m }))
    }

    fn press(from: Value, chat: i64) -> Update {
        parse(json!({ "update_id": 1, "callback_query": {
            "id": "q", "from": from, "chat_instance": "x", "data": "ap:1",
            "message": { "message_id": 9, "date": 1, "text": "ask", "chat": { "id": chat, "type": "supergroup", "title": "t" } },
        }}))
    }

    #[test]
    fn only_owners_in_the_group_get_through() {
        let (_dir, cfg) = cfg();
        let ok = |u| accept(&cfg, "codex", u).is_some();
        assert!(ok(message(user(7, false), CHAT, json!({}))));
        assert!(!ok(message(user(8, false), CHAT, json!({}))), "stranger");
        assert!(!ok(message(user(7, true), CHAT, json!({}))), "bot");
        assert!(!ok(message(user(7, false), CHAT - 1, json!({}))), "other group");
        assert!(ok(press(user(7, false), CHAT)));
        assert!(!ok(press(user(8, false), CHAT)), "a stranger taps a button");
        assert!(!ok(press(user(7, false), CHAT - 1)));
    }

    #[test]
    fn a_thread_id_is_a_topic_only_in_forums() {
        let (_dir, cfg) = cfg();
        let topic = |extra| match accept(&cfg, "codex", message(user(7, false), CHAT, extra)) {
            Some(Accepted::Message(m)) => m.topic_id,
            other => panic!("{other:?}"),
        };
        assert_eq!(topic(json!({ "message_thread_id": 12 })), None);
        assert_eq!(topic(json!({ "message_thread_id": 12, "is_topic_message": true })), Some(12));
    }

    #[test]
    fn nothing_is_read_from_a_room_that_only_shows_things() {
        let (_dir, mut cfg) = cfg();
        cfg.telegram.inner = Some(Place { chat_id: CHAT, topic_id: Some(12) });
        let ok = |topic: i32| {
            let extra = json!({ "message_thread_id": topic, "is_topic_message": true });
            accept(&cfg, "codex", message(user(7, false), CHAT, extra)).is_some()
        };
        assert!(!ok(12) && ok(13));
    }

    #[test]
    fn posts_say_who_is_meant_and_where_they_belong() {
        let post = |room, kind, sender: &str, to: &[&str], subject: Option<&str>| {
            render(&Post {
                delivery_id: 1,
                message_id: "m".into(),
                bot: sender.into(),
                sender: sender.into(),
                room,
                chat_id: CHAT,
                topic_id: None,
                project: "demo".into(),
                subject: subject.map(str::to_owned),
                kind,
                recipients: to.iter().map(ToString::to_string).collect(),
                body: "text".into(),
                created_ms: 0,
                approval: None,
            })
        };
        use Room::{Inner, Main};
        assert_eq!(post(Main, Kind::Answer, "codex", &[OWNER], None), "text");
        assert_eq!(post(Main, Kind::Question, "codex", &["agy", "claude"], None), "→ @agy @claude\ntext");
        assert_eq!(post(Main, Kind::Notice, COORDINATOR, &[], None), "⚙️ text");
        assert_eq!(post(Inner, Kind::Answer, "agy", &["codex"], Some("part 2")), "[demo, part 2] → @codex\ntext");
        assert_eq!(post(Inner, Kind::Critique, "agy", &[], Some("D1 v1")), "[demo] text");
        assert_eq!(post(Inner, Kind::Notice, COORDINATOR, &[], None), "[demo] ⚙️ text");
    }

    proptest::proptest! {
        #[test]
        fn splitting_keeps_every_word_and_the_limit(text in "[a-zé😀 \n]{0,9000}") {
            let parts = split(&text);
            proptest::prop_assert!(parts.iter().all(|p| !p.is_empty() && p.encode_utf16().count() <= MAX_MESSAGE));
            let letters = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            proptest::prop_assert_eq!(letters(&parts.concat()), letters(&text));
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
        assert_eq!(parts.concat().chars().count(), 3000);

        let parts = split(&"x".repeat(50_000));
        assert_eq!(parts.len(), MAX_PARTS + 1);
        assert!(parts.last().unwrap().contains("more characters"));
    }
}
