//! The structured block an agent may append to its reply.
//!
//! An agent's prose is only ever displayed. Anything that should *do*
//! something has to be in one fenced `team` block at the end of the reply,
//! which is parsed here against a closed list of actions:
//!
//! ````text
//! I looked at the lock and it is not fair.
//!
//! ```team
//! [{"type": "send_message", "to": ["claude"], "text": "Is starvation acceptable here?"}]
//! ```
//! ````

use serde::{Deserialize, Serialize};

pub const MAX_ACTIONS: usize = 8;
pub const MAX_TEXT: usize = 8_000;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    SendMessage {
        to: Vec<String>,
        text: String,
    },
    Broadcast {
        text: String,
    },
    DelegateTask {
        to: String,
        description: String,
    },
    ProposeDecision {
        proposal: String,
        #[serde(default)]
        rationale: String,
    },
    Prefer {
        option: String,
    },
    Vote {
        decision_id: String,
        version: i64,
        choice: Choice,
        #[serde(default)]
        rationale: String,
    },
    Review {
        verdict: Verdict,
        #[serde(default)]
        comments: String,
    },
    PlanWork {
        parts: Vec<PlannedPart>,
    },
    Remember {
        note: String,
    },
}

/// One part of a plan, as the lead agent writes it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedPart {
    pub id: String,
    pub agent: String,
    pub title: String,
    pub task: String,
    /// Parts that have to be finished first.
    #[serde(default)]
    pub after: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    Approve,
    Object,
    Abstain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    Changes,
}

#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    /// Text for people, with the action block removed.
    pub text: String,
    pub actions: Vec<Action>,
    /// Why the action block was ignored, if it was.
    pub problem: Option<String>,
}

pub fn parse_reply(raw: &str) -> Reply {
    let raw = raw.trim();
    let Some((before, block)) = split_block(raw) else {
        return Reply { text: raw.to_owned(), ..Default::default() };
    };
    let text = before.trim_end().to_owned();
    match parse_actions(block) {
        Ok(actions) => Reply { text, actions, problem: None },
        Err(problem) => Reply { text, actions: vec![], problem: Some(problem) },
    }
}

/// The block must be the last thing in the reply, so quoting the format in the
/// middle of an explanation never triggers anything.
fn split_block(raw: &str) -> Option<(&str, &str)> {
    let body = raw.strip_suffix("```")?;
    let open = body.rfind("```team")?;
    if open != 0 && !raw[..open].ends_with('\n') {
        return None;
    }
    let after = &body[open + "```team".len()..];
    let (info, block) = after.split_once('\n')?;
    if !info.trim().is_empty() || block.contains("\n```") {
        return None;
    }
    Some((&raw[..open], block))
}

fn parse_actions(block: &str) -> Result<Vec<Action>, String> {
    let value: serde_json::Value = serde_json::from_str(block).map_err(|e| format!("not valid JSON ({e})"))?;
    let items = match value {
        serde_json::Value::Array(items) => items,
        single @ serde_json::Value::Object(_) => vec![single],
        _ => return Err("expected a list of actions".into()),
    };
    if items.len() > MAX_ACTIONS {
        return Err(format!("{} actions, the limit is {MAX_ACTIONS}", items.len()));
    }
    items
        .into_iter()
        .map(|item| {
            let action: Action = serde_json::from_value(item).map_err(|e| e.to_string())?;
            match action.longest_text() {
                0 => Err("an action has empty text".into()),
                n if n > MAX_TEXT => Err(format!("text of {n} bytes, the limit is {MAX_TEXT}")),
                _ => Ok(action),
            }
        })
        .collect()
}

impl Action {
    /// Length of the main text; zero means a required text is blank.
    fn longest_text(&self) -> usize {
        match self {
            Action::SendMessage { text, .. } | Action::Broadcast { text } => text.trim().len(),
            Action::DelegateTask { description, .. } => description.trim().len(),
            Action::ProposeDecision { proposal, rationale } => match proposal.trim().len() {
                0 => 0,
                n => n.max(rationale.len()),
            },
            Action::Prefer { option } => option.trim().len(),
            Action::Remember { note } => note.trim().len(),
            Action::Vote { rationale, .. } => rationale.len().max(1),
            Action::Review { comments, .. } => comments.len().max(1),
            Action::PlanWork { parts } => {
                let blank = parts.iter().any(|p| p.title.trim().is_empty() || p.task.trim().is_empty());
                let longest = parts.iter().map(|p| p.task.len().max(p.title.len())).max();
                longest.filter(|_| !blank).unwrap_or(0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_has_no_actions() {
        let r = parse_reply("  just an answer, @codex ```code``` ");
        assert_eq!(r.text, "just an answer, @codex ```code```");
        assert!(r.actions.is_empty() && r.problem.is_none());
    }

    proptest::proptest! {
        #[test]
        fn any_reply_can_be_parsed(text in "\\PC{0,30}", block in "[\\[\\]{}\":,a-z\\n é]{0,60}", end in "(```)?") {
            let raw = format!("{text}\n```team\n{block}{end}");
            let reply = parse_reply(&raw);
            proptest::prop_assert!(raw.contains(&reply.text) && reply.actions.len() <= MAX_ACTIONS);
            parse_reply(&text);
        }
    }

    #[test]
    fn trailing_block_is_parsed_and_removed() {
        let r = parse_reply(
            "See below.\n\n```team\n[{\"type\":\"send_message\",\"to\":[\"codex\"],\"text\":\"why?\"}]\n```\n",
        );
        assert_eq!(r.text, "See below.");
        assert_eq!(r.actions, [Action::SendMessage { to: vec!["codex".into()], text: "why?".into() }]);
    }

    #[test]
    fn a_block_quoted_in_the_middle_does_nothing() {
        let r = parse_reply("Use this:\n```team\n[{\"type\":\"broadcast\",\"text\":\"x\"}]\n```\nOk?");
        assert!(r.actions.is_empty());
        assert!(r.text.contains("broadcast"));
    }

    #[test]
    fn unknown_actions_and_fields_reject_the_whole_block() {
        for bad in [
            r#"[{"type":"run_shell","cmd":"rm -rf /"}]"#,
            r#"[{"type":"broadcast","text":"hi","sender":"owner"}]"#,
            r#"[{"type":"remember","note":"ok"},{"type":"broadcast","text":" "}]"#,
            "{oops",
        ] {
            let r = parse_reply(&format!("text\n```team\n{bad}\n```"));
            assert!(r.actions.is_empty(), "{bad}");
            assert!(r.problem.is_some(), "{bad}");
            assert_eq!(r.text, "text");
        }
    }

    #[test]
    fn too_many_actions_are_rejected() {
        let many = [r#"{"type":"broadcast","text":"x"}"#; MAX_ACTIONS + 1].join(",");
        assert!(parse_reply(&format!("```team\n[{many}]\n```")).problem.is_some());
    }
}
