//! Keeps bot tokens and obvious credentials out of logs and chat messages.
//!
//! The Telegram token is part of the request URL, so even an ordinary network
//! error would print it.

use std::sync::{PoisonError, RwLock};

/// A poisoned lock is ignored: printing a secret would be worse.
static SECRETS: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Register a value that must never be printed.
pub fn register(secret: &str) {
    if secret.len() >= 8 {
        let mut all = SECRETS.write().unwrap_or_else(PoisonError::into_inner);
        if !all.iter().any(|s| s == secret) {
            all.push(secret.to_owned());
        }
    }
}

const PREFIXES: [&str; 8] = ["sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "AKIA", "AIza", "Bearer "];

pub fn redact(text: &str) -> String {
    let mut out = text.to_owned();
    for secret in SECRETS.read().unwrap_or_else(PoisonError::into_inner).iter() {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[redacted]");
        }
    }
    for prefix in PREFIXES {
        out = mask_after(&out, prefix);
    }
    mask_bot_tokens(&out)
}

/// Telegram bot tokens, also those of bots we do not know: the number of the
/// bot, a colon, and 35 characters.
fn mask_bot_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(':') {
        let (before, tail) = (&rest[..at], &rest[at + 1..]);
        let id = before.len() - before.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        let key = tail.find(|c: char| !(c.is_ascii_alphanumeric() || "-_".contains(c))).unwrap_or(tail.len());
        if id >= 6 && key >= 30 {
            out.push_str(&before[..at - id]);
            out.push_str("[redacted]");
            rest = &tail[key..];
        } else {
            out.push_str(&rest[..=at]);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Replace `prefix` plus a following run of 12 or more token characters.
fn mask_after(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(prefix) {
        let tail = &rest[at + prefix.len()..];
        let len = tail.find(|c: char| !(c.is_ascii_alphanumeric() || "-_./+=".contains(c))).unwrap_or(tail.len());
        out.push_str(&rest[..at]);
        if len >= 12 {
            out.push_str("[redacted]");
        } else {
            out.push_str(&rest[at..at + prefix.len() + len]);
        }
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_registered_and_well_known_secrets() {
        register("123456:TEST-bot-token");
        let text = redact("GET https://x/bot123456:TEST-bot-token/getMe sk-abcdefghijklmnop end");
        assert_eq!(text, "GET https://x/bot[redacted]/getMe [redacted] end");
    }

    proptest::proptest! {
        #[test]
        fn a_secret_never_survives(before in "\\PC{0,40}", after in "\\PC{0,40}") {
            let secret = "987654:PROPERTY-test-token";
            register(secret);
            let text = redact(&format!("{before}{secret}{after}"));
            proptest::prop_assert!(!text.contains(secret));
        }

        #[test]
        fn any_text_can_be_checked(text in "((sk-|ghp_|Bearer |AKIA|[0-9]{8}:[a-z]{28,36})?\\PC{0,20}){0,6}") {
            let once = redact(&text);
            proptest::prop_assert_eq!(redact(&once), once);
        }
    }

    #[test]
    fn hides_tokens_of_unknown_bots() {
        let token = format!("{}:{}", 123_456_789, "AbC-d_0".repeat(5));
        assert_eq!(redact(&format!("T={token}, é:{token}")), "T=[redacted], é:[redacted]");
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        assert_eq!(redact("a task-list and sk-short"), "a task-list and sk-short");
        let times = "at 12:30:45, port 80800000:80, commit 12345678: fix";
        assert_eq!(redact(times), times);
    }
}
