//! Who may do what. Decided here and never by a model: the standing rules for
//! requests of an agent, and the choices the owner has at each gate.

use std::path::Path;

use crate::agents::{Operation, PermissionRequest};
use crate::domain::{Access, Gate};
use crate::redact::redact;
use crate::workspace;

/// A request longer than this cannot be shown completely, and nobody should
/// approve what they cannot see.
pub const MAX_REQUEST: usize = 3_000;

/// Questions that one turn may have open at the same time. More would only bury
/// the one that matters.
pub const MAX_QUESTIONS: usize = 5;

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Refuse,
    Ask,
}

/// Longest text to decide about, in the units in which Telegram counts. It has
/// to fit into the messages that one post may have, see `telegram::send`.
pub const MAX_SHOWN: usize = 12_000;

/// The same for a text that the owner decides about, as they would see it.
pub fn unreadable(text: &str) -> Option<String> {
    let shown = visible(text);
    let length = shown.encode_utf16().count();
    if length > MAX_SHOWN {
        Some(format!("the owner has to read all of it and would see {length} characters, so at most {MAX_SHOWN}"))
    } else if redact(&shown) != shown {
        Some("it contains what looks like a credential, which is never shown to the owner".into())
    } else {
        None
    }
}

/// Why the owner cannot be asked about a request: they would not see all of it.
pub fn unshowable(summary: &str) -> Option<&'static str> {
    if summary.chars().count() > MAX_REQUEST {
        Some("is too long to show you completely")
    } else if redact(summary) != summary {
        Some("contains what looks like a credential, which is never shown here")
    } else {
        None
    }
}

/// Text of an agent as it really is: characters that nobody sees, or that turn
/// the order of others around, are spelled out.
pub fn visible(text: &str) -> String {
    let is_hidden = |c: char| match c {
        '\n' | '\t' => false,
        '\u{ad}' | '\u{61c}' | '\u{180b}'..='\u{180f}' | '\u{feff}' => true,
        '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => true,
        '\u{e0000}'..='\u{e0fff}' => true,
        // Letters that show as nothing.
        '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}' => true,
        _ => c.is_control(),
    };
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_hidden(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// The standing rules for what an agent wants to do during a turn. Anything not
/// clearly harmless is asked, anything that reaches past the owner is refused.
pub fn judge(access: Access, workspace: &Path, r: &PermissionRequest) -> Verdict {
    let all = |fits: fn(&Path, &Path) -> bool| !r.paths.is_empty() && r.paths.iter().all(|p| fits(workspace, p));
    match (r.operation, access) {
        (Operation::Read, _) if all(workspace::contains) => Verdict::Allow,
        (Operation::Edit, Access::Write) if all(workspace::may_change) => Verdict::Allow,
        (Operation::Edit, Access::ReadOnly) => Verdict::Refuse,
        (Operation::Execute, _) if is_forbidden(&r.summary) => Verdict::Refuse,
        _ if unshowable(&r.summary).is_some() => Verdict::Refuse,
        _ => Verdict::Ask,
    }
}

/// Commands that go around a gate of the workflow. This catches an agent that
/// means well; what stops the others is that it has no credentials for it.
fn is_forbidden(command: &str) -> bool {
    let words: Vec<&str> = command.split(|c: char| c.is_whitespace() || "'\"();&|`".contains(c)).collect();
    let words: Vec<&str> = words.into_iter().filter(|w| !w.is_empty()).collect();
    let runs = |program: &str, then: &[&str]| {
        words.iter().enumerate().any(|(i, w)| {
            let name = w.rsplit('/').next().unwrap_or(w);
            name == program && (then.is_empty() || words[i + 1..].iter().take(8).any(|w| then.contains(w)))
        })
    };
    runs("git", &["push"]) || runs("gh", &["merge", "create", "api", "auth"]) || runs("sudo", &[]) || runs("doas", &[])
}

// ---- buttons -----------------------------------------------------------------------

pub const YES: &str = "y";
/// Wants something else. The owner then says what.
pub const CHANGE: &str = "c";
pub const NO: &str = "n";
/// Go on without the last steps: keep the branch, or leave the pull request open.
pub const ENOUGH: &str = "e";
pub const CANCEL: &str = "x";

/// The choices of a gate with fixed ones.
pub fn choices(gate: Gate) -> &'static [(&'static str, &'static str)] {
    match gate {
        Gate::Plan => &[(YES, "✅ Approve plan"), (CHANGE, "✏️ Request changes"), (CANCEL, "🛑 Cancel")],
        Gate::Review => &[(YES, "✅ Accept anyway"), (NO, "🔁 Another round"), (CANCEL, "🛑 Cancel")],
        Gate::PushPr => &[
            (YES, "✅ Push and open PR"),
            (CHANGE, "✏️ Request changes"),
            (ENOUGH, "📦 Keep it local"),
            (CANCEL, "🛑 Cancel"),
        ],
        Gate::Merge => &[(YES, "✅ Approve merge"), (CHANGE, "✏️ Request changes"), (ENOUGH, "📬 Leave the PR open")],
        Gate::Reopen => &[(YES, "↩️ Open it again"), (NO, "Leave it")],
        Gate::Interrupted => &[(YES, "▶️ Go on from there"), (NO, "🧹 Discard and start again"), (CANCEL, "🛑 Cancel")],
        Gate::Topic => &[(YES, "Create another one"), (NO, "I will use /bind")],
        Gate::Skill => &[(YES, "✅ Trust this version"), (NO, "Leave it out")],
        Gate::Permission => &[(YES, "✅ Allow once"), (NO, "❌ Deny")],
        // These depend on the question.
        Gate::Decision | Gate::Project => &[],
    }
}

/// Button data, at most 64 bytes: `a:<id>:<choice>`.
pub fn button(id: &str, choice: &str) -> String {
    format!("a:{id}:{choice}")
}

pub fn parse_button(data: &str) -> Option<(&str, &str)> {
    let (id, choice) = data.strip_prefix("a:")?.split_once(':')?;
    let is_plain = |s: &str, max| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric());
    (is_plain(id, 40) && is_plain(choice, 4)).then_some((id, choice))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::new_id;

    #[test]
    fn only_harmless_requests_pass_without_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let check = |operation, access, path: &str| {
            let paths = if path.is_empty() { vec![] } else { vec![root.join(path)] };
            judge(access, root, &PermissionRequest { operation, summary: String::new(), detail: String::new(), paths })
        };
        use {Access::*, Operation::*};
        assert_eq!(check(Read, ReadOnly, "a.rs"), Verdict::Allow);
        assert_eq!(check(Edit, Write, "a.rs"), Verdict::Allow);
        assert_eq!(check(Edit, ReadOnly, "a.rs"), Verdict::Refuse);
        assert_eq!(check(Edit, Write, "../other/a.rs"), Verdict::Ask);
        assert_eq!(check(Edit, Write, ".git/config"), Verdict::Ask);
        assert_eq!(check(Edit, Write, ".claude/settings.json"), Verdict::Ask, "it can make the next agent run things");
        assert_eq!(check(Read, ReadOnly, ".claude/settings.json"), Verdict::Allow);
        assert_eq!(check(Edit, Write, ""), Verdict::Ask, "unknown target");
        assert_eq!(check(Read, ReadOnly, "/etc/passwd"), Verdict::Ask);
        for access in [ReadOnly, Write] {
            assert_eq!(check(Execute, access, "a.rs"), Verdict::Ask);
            assert_eq!(check(Other, access, "a.rs"), Verdict::Ask);
        }
    }

    #[test]
    fn commands_around_the_gates_are_refused_at_once() {
        let check = |summary: String| {
            let request =
                PermissionRequest { operation: Operation::Execute, summary, detail: String::new(), paths: vec![] };
            judge(Access::Write, Path::new("/"), &request)
        };
        for command in [
            "$ git push origin HEAD",
            "$ cd x && /usr/bin/git -C . push --force",
            "bash -lc 'gh pr merge 3 --admin'",
            "$ gh api repos/o/r/merges",
            "$ sudo rm x",
        ] {
            assert_eq!(check(command.into()), Verdict::Refuse, "{command}");
        }
        for command in ["$ git status", "$ cargo test push", "$ git log --oneline", "$ ls gh"] {
            assert_eq!(check(command.into()), Verdict::Ask, "{command}");
        }
        assert_eq!(check("x".repeat(MAX_REQUEST + 1)), Verdict::Refuse, "nobody can read it to the end");
        let header = format!("$ curl -H 'Authorization: Bearer {}'", "x".repeat(20));
        assert_eq!(check(header), Verdict::Refuse, "only a part of it would be shown");
    }

    #[test]
    fn nothing_hides_in_what_the_owner_reads() {
        assert_eq!(visible("cargo test\n\tüöä 🔐"), "cargo test\n\tüöä 🔐");
        assert_eq!(visible("rm \u{202e}x\u{200b}\r"), "rm \\u{202e}x\\u{200b}\\u{d}");
    }

    #[test]
    fn a_text_to_decide_about_is_readable_to_the_end() {
        assert_eq!(unreadable(&"x".repeat(MAX_SHOWN)), None);
        assert!(unreadable(&"x".repeat(MAX_SHOWN + 1)).unwrap().contains("at most"));
        // Two units each, or spelled out as eight characters.
        assert!(unreadable(&"😀".repeat(MAX_SHOWN / 2 + 1)).is_some());
        assert!(unreadable(&"\u{200b}".repeat(MAX_SHOWN / 7)).is_some());
        let header = format!("It begins with -----BEGIN RSA PRIVATE {}-----", "KEY");
        assert!(unreadable(&header).unwrap().contains("credential"));
    }

    #[test]
    fn buttons_fit_telegram_and_survive_a_round_trip() {
        let id = new_id();
        for gate in Gate::ALL {
            for (choice, _) in choices(*gate) {
                let data = button(&id, choice);
                assert!(data.len() <= 64, "{data}");
                assert_eq!(parse_button(&data), Some((id.as_str(), *choice)));
            }
        }
        for bad in ["", "a:", "a:x", "a:x:", "a::y", "b:x:y", "a:x:y:z", "a:x:yyyyy", "a:../x:y"] {
            assert_eq!(parse_button(bad), None, "{bad}");
        }
    }

    proptest::proptest! {
        #[test]
        fn no_button_data_is_a_problem(data in "(a:)?\\PC{0,64}") {
            parse_button(&data);
            is_forbidden(&data);
        }
    }
}
