//! The calls an agent may make. What they do, and whether they are allowed, is
//! decided by the orchestration; here they only get a shape.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::evidence::Report;
use crate::domain::{Access, Agent, Role, Stage};
use crate::redact::redact;

/// Fence of the block that does the same as the tools, for agents without MCP.
const FENCE: &str = "```clawmesh";
const MAX_CALLS: usize = 8;
const MAX_SIZE: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "tool", content = "arguments", rename_all = "snake_case")]
pub enum Call {
    ListAgents(Nothing),
    DelegateTask(Delegate),
    SendMessage(Note),
    GetTaskStatus(TaskRef),
    ReadInbox(Nothing),
    ReportResult(Report),
    ProposeTransition(Transition),
    RequestApproval(Question),
    ListSkills(Nothing),
    LoadSkill(SkillRef),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nothing {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegate {
    pub target: Agent,
    pub role: Role,
    pub instructions: String,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    /// Such as `plan:v2`.
    #[serde(default)]
    pub input_artifacts: Vec<String>,
    #[serde(default = "read_only")]
    pub access: Access,
    /// Tasks that have to be over first, such as `T-12`.
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

fn read_only() -> Access {
    Access::ReadOnly
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note {
    /// An agent, `lead` or `owner`.
    pub to: String,
    pub text: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRef {
    pub task_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub to: Stage,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub question: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillRef {
    pub name: String,
}

impl Call {
    /// Credentials are taken out before anything is stored.
    pub fn parse(tool: &str, arguments: Value) -> Result<Self, String> {
        let arguments = if arguments.is_null() { json!({}) } else { arguments };
        let text = arguments.to_string();
        if text.len() > MAX_SIZE {
            return Err(format!("the arguments are larger than {} KB", MAX_SIZE / 1024));
        }
        let arguments = masked(arguments);
        serde_json::from_value(json!({ "tool": tool, "arguments": arguments })).map_err(|e| format!("{tool}: {e}"))
    }
}

/// Each text for itself: what looks like the beginning of a key in one of them
/// must not swallow the next.
fn masked(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact(&text)),
        Value::Array(list) => list.into_iter().map(masked).collect(),
        Value::Object(fields) => fields.into_iter().map(|(name, value)| (name, masked(value))).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) => value,
    }
}

/// A reply, and the calls in the block at its end.
#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    pub calls: Vec<Result<Call, String>>,
}

/// Only a block at the very end counts. One in the middle is something the
/// agent quotes or explains. Credentials are taken out of the text as well.
pub fn read_reply(reply: &str) -> Reply {
    let whole = reply.trim_end();
    let plain = || Reply { text: redact(whole.trim()), calls: vec![] };
    let Some(inner) = whole.strip_suffix("```") else { return plain() };
    let Some(at) = inner.rfind(FENCE) else { return plain() };
    let body = &inner[at + FENCE.len()..];
    let starts_line = at == 0 || inner[..at].ends_with('\n');
    if !starts_line || !body.starts_with(['\n', '\r']) || body.contains("\n```") {
        return plain();
    }
    let text = redact(inner[..at].trim());
    if body.len() > MAX_SIZE {
        return Reply { text, calls: vec![Err("the block is too large".into())] };
    }
    let calls = match serde_json::from_str::<Value>(body) {
        Ok(Value::Array(list)) if list.len() > MAX_CALLS => vec![Err(format!("at most {MAX_CALLS} calls in a block"))],
        Ok(Value::Array(list)) => list.into_iter().map(one).collect(),
        Ok(value) => vec![one(value)],
        Err(e) => vec![Err(format!("the block is not valid JSON: {e}"))],
    };
    Reply { text, calls }
}

fn one(value: Value) -> Result<Call, String> {
    let Value::Object(mut fields) = value else { return Err("a call is an object with tool and arguments".into()) };
    let Some(Value::String(tool)) = fields.remove("tool") else {
        return Err("a call needs the name of its tool".into());
    };
    let arguments = fields.remove("arguments").unwrap_or(Value::Null);
    match fields.keys().next() {
        Some(other) => Err(format!("{tool}: unknown field {other}, expected tool and arguments")),
        None => Call::parse(&tool, arguments),
    }
}

/// The tools as an MCP server lists them.
pub fn definitions() -> Value {
    let text = |about: &str| json!({ "type": "string", "description": about });
    let list = |about: &str| json!({ "type": "array", "items": { "type": "string" }, "description": about });
    let names = |all: Vec<&str>| json!({ "type": "string", "enum": all });
    let agents: Vec<&str> = Agent::ALL.iter().map(|a| a.as_str()).collect();
    // The lead and the auditor are chosen by the runtime.
    let roles: Vec<&str> =
        Role::ALL.iter().filter(|r| !matches!(r, Role::Lead | Role::QualityAuditor)).map(|r| r.as_str()).collect();
    let tool = |name: &str, about: &str, properties: Value, required: &[&str]| {
        json!({
            "name": name, "description": about,
            "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
        })
    };
    let finding = json!({
        "type": "object",
        "properties": {
            "id": { "type": "string" },
            "severity": names(vec!["blocker", "major", "minor", "suggestion"]),
            "summary": { "type": "string" },
            "evidence": text("File and line, or how to reproduce it."),
            "path": { "type": "string" }, "line": { "type": "integer" },
            "suggested_fix": { "type": "string" },
        },
        "required": ["severity", "summary", "evidence"],
    });
    let covered = json!({
        "type": "object",
        "properties": {
            "criterion": text("AC-1 for the first acceptance criterion of the plan, and so on."),
            "status": names(vec!["verified", "gap", "not_run", "external_pending", "not_applicable"]),
            "evidence": text("What shows it, or what is missing."),
            "checks": list("Required checks that passed on this commit and show it."),
        },
        "required": ["criterion", "status", "evidence"],
    });
    let earlier = json!({
        "type": "object",
        "properties": {
            "id": text("The id the runtime gave the finding, such as F-3."),
            "disposition": names(vec!["fixed", "still_open", "invalid"]),
            "evidence": { "type": "string" },
        },
        "required": ["id", "disposition", "evidence"],
    });
    let assignment = json!({
        "type": "object",
        "properties": { "target": names(agents.clone()), "instructions": { "type": "string" } },
        "required": ["target", "instructions"],
    });
    json!([
        tool("list_agents", "Which agents can work in this job right now, and what they may do.", json!({}), &[]),
        tool(
            "delegate_task",
            "Give a bounded task to another agent. Returns its id at once; end your turn to wait for the result, \
             which then comes to you as a message.",
            json!({
                "target": names(agents), "role": names(roles),
                "instructions": text("Complete and self-contained: the other agent does not know your conversation."),
                "acceptance_criteria": list("How the result can be checked."),
                "input_artifacts": list("Artifacts it needs, such as plan:v2."),
                "access": names(vec!["read_only", "write"]),
                "depends_on": list("Tasks that must be over first, such as T-12."),
                "idempotency_key": text("The same key does not create a second task."),
            }),
            &["target", "role", "instructions"],
        ),
        tool(
            "send_message",
            "Send a short message to another agent of this job, to the lead, or to the owner in Telegram.",
            json!({
                "to": text("claude, codex, opencode, agy, lead or owner"), "text": { "type": "string" },
                "idempotency_key": { "type": "string" },
            }),
            &["to", "text"],
        ),
        tool(
            "get_task_status",
            "State and result of a task of this job.",
            json!({ "task_id": text("T-12") }),
            &["task_id"]
        ),
        tool("read_inbox", "Messages for you that you have not read yet.", json!({}), &[]),
        tool(
            "report_result",
            "Hand in the structured result of your task. Calling it again replaces it. Fields by kind: \
             plan: problem, design, acceptance_criteria, assumptions, affected_files, alternatives, risks, test_plan, \
             rollback, dissent, assignments. \
             review: reviewed, verdict, findings, verification. \
             research: summary, findings (strings), sources, alternatives, uncertainty, recommendation. \
             work: summary, known_issues. pr_text: title, body. \
             audit: subject, verdict, coverage, findings, prior_findings, limitations, verification.",
            json!({
                "kind": names(vec!["plan", "review", "research", "work", "pr_text", "audit"]),
                "problem": { "type": "string" }, "design": { "type": "string" },
                "acceptance_criteria": list("Needed for a plan."),
                "assumptions": list("plan"), "affected_files": list("plan"), "alternatives": list("plan, research"),
                "risks": list("plan"), "test_plan": list("plan"), "rollback": text("plan"),
                "dissent": list("plan: opinions you did not follow"),
                "assignments": { "type": "array", "items": assignment, "description": "plan: only if several must write" },
                "reviewed": text("review: exactly what you were given, such as plan:v2 or the full commit id"),
                "verdict": names(vec!["approved", "changes_requested"]),
                "findings": {
                    "type": "array", "items": { "anyOf": [finding, { "type": "string" }] },
                    "description": "Objects for a review or an audit, strings for research.",
                },
                "verification": text("review, audit: what you really read and ran"),
                "subject": text("audit: exactly the subject you were given"),
                "coverage": {
                    "type": "array", "items": covered,
                    "description": "audit: every acceptance criterion of the plan, once",
                },
                "prior_findings": {
                    "type": "array", "items": earlier,
                    "description": "audit: every earlier finding that you were given with an id",
                },
                "limitations": list("audit: what you could not check"),
                "summary": text("research, work"), "sources": list("research"), "uncertainty": list("research"),
                "recommendation": text("research"), "known_issues": list("work"),
                "title": text("pr_text"), "body": text("pr_text"),
            }),
            &["kind"],
        ),
        tool(
            "propose_transition",
            "Lead only. Ask the runtime to go back to planning because the approved plan does not fit any more. All \
             other steps follow by themselves from the evidence.",
            json!({ "to": names(vec!["plan"]), "reason": { "type": "string" } }),
            &["to", "reason"],
        ),
        tool(
            "request_approval",
            "Lead only. Ask the owner to decide something you cannot know. End your turn to wait for the answer.",
            json!({ "question": { "type": "string" }, "options": list("Two to four short answers.") }),
            &["question", "options"],
        ),
        tool("list_skills", "Names and descriptions of the skills of this job.", json!({}), &[]),
        tool("load_skill", "The complete text of one skill.", json!({ "name": { "type": "string" } }), &["name"]),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(json: &str) -> String {
        format!("Done.\n\n```clawmesh\n{json}\n```\n")
    }

    #[test]
    fn a_block_at_the_end_is_read_and_taken_out_of_the_text() {
        let reply = read_reply(&block(
            r#"[{"tool":"delegate_task","arguments":{"target":"codex","role":"plan_reviewer","instructions":"Look"}},
                {"tool":"read_inbox"}]"#,
        ));
        assert_eq!(reply.text, "Done.");
        assert!(matches!(&reply.calls[0], Ok(Call::DelegateTask(d)) if d.access == Access::ReadOnly));
        assert_eq!(reply.calls[1], Ok(Call::ReadInbox(Nothing {})));
        let single = read_reply(&block(r#"{"tool":"report_result","arguments":{"kind":"work","summary":"x"}}"#));
        assert!(matches!(&single.calls[..], [Ok(Call::ReportResult(Report::Work(_)))]));
    }

    #[test]
    fn a_block_anywhere_else_is_only_text() {
        let quoted = format!("{}\nThat is how it works.", block(r#"{"tool":"read_inbox"}"#).trim_end());
        for text in [quoted.as_str(), "```json\n{}\n```", "plain", "x ```clawmesh {}```", "```clawmesh", ""] {
            let reply = read_reply(text);
            assert_eq!((reply.text.as_str(), reply.calls.len()), (text.trim(), 0), "{text}");
        }
    }

    #[test]
    fn mistakes_are_explained() {
        let error = |json: &str| read_reply(&block(json)).calls.remove(0).unwrap_err();
        assert!(error("[{").contains("not valid JSON"));
        assert!(error(r#"{"tool":"exec","arguments":{"command":"ls"}}"#).contains("exec"));
        assert!(error(r#"{"tool":"load_skill"}"#).contains("name"));
        assert!(error(r#"{"tool":"load_skill","arguments":{"name":"a","job":"J-2"}}"#).contains("job"));
        assert!(error(r#"{"tool":"read_inbox","job_id":3}"#).contains("job_id"));
        assert!(error(&format!("[{}]", ["{}"; 9].join(","))).contains("at most 8"));
        assert!(Call::parse("send_message", json!({ "to": "x".repeat(MAX_SIZE), "text": "" })).is_err());
    }

    #[test]
    fn every_tool_is_described_and_understood() {
        let all = definitions();
        let names: Vec<&str> = all.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names.len(), 10);
        for name in names {
            let error = Call::parse(name, json!({ "no_such_field": 1 })).unwrap_err();
            assert!(!error.contains("unknown variant `"), "{name}: {error}");
        }
    }

    #[test]
    fn credentials_do_not_get_past_the_door() {
        let key = format!("{}{}", "ghp_", "a1b2".repeat(9));
        let call = Call::parse("send_message", json!({ "to": "lead", "text": format!("use {key} now") })).unwrap();
        assert!(matches!(call, Call::SendMessage(n) if n.text == "use [redacted] now"));

        // The beginning of a private key neither hides what follows nor keeps
        // the rest from being looked at.
        let begin = format!("-----BEGIN RSA PRIVATE {}-----", "KEY");
        let text = format!("It has `{begin}` and {key} too.");
        let call = Call::parse("send_message", json!({ "to": "lead", "text": text })).unwrap();
        assert!(matches!(call, Call::SendMessage(n) if n.text == "It has `[redacted]` and [redacted] too."));
        let reply = read_reply(&format!(
            "The file contains {begin}, as it should.\n{}",
            block(r#"{"tool":"report_result","arguments":{"kind":"work","summary":"x"}}"#)
        ));
        assert!(reply.text.starts_with("The file contains [redacted], as it should."), "{}", reply.text);
        assert!(matches!(&reply.calls[..], [Ok(Call::ReportResult(_))]));
    }

    proptest::proptest! {
        #[test]
        fn no_reply_is_a_problem(text in "(\\PC|\n|```|```clawmesh\n|\\{\"tool\":|\\[|\\]|\\}){0,30}") {
            let reply = read_reply(&text);
            proptest::prop_assert!(reply.text.len() <= text.len());
        }
    }
}
