//! What agents hand in, and what counts as proof. Everything here comes from a
//! model and is checked before it is stored.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt::Write;

use super::{Agent, clip};

/// Longest text of one field. Longer ones are refused, not cut.
const MAX_TEXT: usize = 8_000;
const MAX_ITEMS: usize = 50;
/// The owner decides about a plan and the text of a pull request, so they are
/// shown to the last word and have to stay readable.
const MAX_PLAN: usize = 12_000;
const MAX_PR_TEXT: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// What is wrong or wanted, in a few sentences.
    pub problem: String,
    /// The chosen design.
    pub design: String,
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub assumptions: Vec<String>,
    #[serde(default)]
    pub affected_files: Vec<String>,
    #[serde(default)]
    pub alternatives: Vec<String>,
    #[serde(default)]
    pub risks: Vec<String>,
    #[serde(default)]
    pub test_plan: Vec<String>,
    #[serde(default)]
    pub rollback: String,
    /// Opinions that were not followed, for a council.
    #[serde(default)]
    pub dissent: Vec<String>,
    /// Who writes what, one after the other. Without it one agent does all.
    #[serde(default)]
    pub assignments: Vec<Assignment>,
}

impl Plan {
    /// Which of these files the plan does not name. A plan may name folders,
    /// and one that names nothing says nothing about this.
    pub fn unnamed<'f>(&self, files: &'f [String]) -> Vec<&'f str> {
        // Agents also write `src/a.rs: add a key` or put the name in quotes.
        let clean = |named: &str| {
            let first = named.split([' ', ':']).next().unwrap_or_default();
            first.trim_matches(['`', '"', '\'', '/']).trim_start_matches("./").to_owned()
        };
        let named: Vec<String> = self.affected_files.iter().map(|f| clean(f)).filter(|f| !f.is_empty()).collect();
        let is_named = |file: &&str| {
            named
                .iter()
                .any(|n| file.strip_prefix(n.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
        };
        if named.is_empty() { vec![] } else { files.iter().map(String::as_str).filter(|f| !is_named(f)).collect() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub target: Agent,
    pub instructions: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Suggestion,
    Minor,
    Major,
    Blocker,
}

impl Severity {
    /// Has to be resolved before the job goes on.
    pub fn blocks(self) -> bool {
        self >= Severity::Major
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    #[serde(default)]
    pub id: String,
    pub severity: Severity,
    pub summary: String,
    /// What shows it: a file and line, or how to reproduce it.
    pub evidence: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub suggested_fix: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    ChangesRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    /// `plan:v2`, or the full commit id for code.
    pub reviewed: String,
    pub verdict: Verdict,
    #[serde(default)]
    pub findings: Vec<Finding>,
    /// What the reviewer really looked at and tried.
    #[serde(default)]
    pub verification: String,
}

impl Review {
    /// A reviewer who approves and reports a major finding has not approved.
    pub fn passes(&self) -> bool {
        self.verdict == Verdict::Approved && !self.findings.iter().any(|f| f.severity.blocks())
    }

    /// Equal for two reviews that ask for the same things.
    pub fn fingerprint(&self) -> String {
        // A set, as for an audit: the same finding twice is one problem.
        let lines: BTreeSet<String> = self.findings.iter().filter(|f| f.severity.blocks()).map(Finding::key).collect();
        super::hash(&lines.into_iter().collect::<Vec<_>>().join("\n"))
    }
}

/// How far one acceptance criterion is shown, in the eyes of an auditor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    /// Evidence that the auditor looked at shows it.
    Verified,
    /// What should show it does not, or does not really test it.
    Gap,
    /// It needs something that was not run.
    NotRun,
    /// Only a person, a provider or a real environment can show it.
    ExternalPending,
    /// The approved plan makes it moot; the evidence says why.
    NotApplicable,
}

impl Coverage {
    /// Has to be repaired before the job goes on.
    pub fn blocks(self) -> bool {
        matches!(self, Coverage::Gap | Coverage::NotRun)
    }

    pub fn label(self) -> &'static str {
        match self {
            Coverage::Verified => "verified",
            Coverage::Gap => "gap",
            Coverage::NotRun => "not run",
            Coverage::ExternalPending => "not verified here",
            Coverage::NotApplicable => "not applicable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Covered {
    /// `AC-1` for the first acceptance criterion of the plan, and so on.
    pub criterion: String,
    pub status: Coverage,
    /// What shows it, or what is missing.
    pub evidence: String,
    /// Required checks of the runtime that show it. Only checks that passed
    /// on the audited commit may be named.
    #[serde(default)]
    pub checks: Vec<String>,
}

/// What became of a blocking finding of an earlier round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Fixed,
    StillOpen,
    /// It was wrong, or the approved plan no longer asks for it.
    Invalid,
}

impl Disposition {
    pub fn label(self) -> &'static str {
        match self {
            Disposition::Fixed => "fixed",
            Disposition::StillOpen => "still open",
            Disposition::Invalid => "invalid",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Earlier {
    /// The id the runtime gave it, such as `F-3`.
    pub id: String,
    pub disposition: Disposition,
    pub evidence: String,
}

/// An independent look at a tested commit, against every acceptance criterion
/// of the plan and the evidence the runtime recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audit {
    /// Exactly the subject the runtime gave: the commit and a digest of the
    /// evidence that was shown.
    pub subject: String,
    pub verdict: Verdict,
    pub coverage: Vec<Covered>,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub prior_findings: Vec<Earlier>,
    /// What the auditor could not check.
    #[serde(default)]
    pub limitations: Vec<String>,
    /// What the auditor really read and compared.
    #[serde(default)]
    pub verification: String,
}

impl Audit {
    /// Approved, and nothing in it contradicts that.
    pub fn passes(&self) -> bool {
        self.verdict == Verdict::Approved && self.blocking().next().is_none()
    }

    /// Everything in it that stands in the way, as lines for people.
    pub fn blocking(&self) -> impl Iterator<Item = String> + '_ {
        let findings = self.findings.iter().filter(|f| f.severity.blocks()).map(Finding::render);
        let gaps = self.coverage.iter().filter(|c| c.status.blocks()).map(Covered::render);
        let open = self.prior_findings.iter().filter(|e| e.disposition == Disposition::StillOpen).map(Earlier::render);
        findings.chain(gaps).chain(open)
    }

    /// Equal for two audits that ask for the same things. `earlier` finds the
    /// finding behind an id, so that a finding marked as still open equals the
    /// same finding reported again.
    pub fn fingerprint(&self, earlier: impl Fn(&str) -> Option<Finding>) -> String {
        let open = self.prior_findings.iter().filter(|e| e.disposition == Disposition::StillOpen);
        let lines: BTreeSet<String> = self
            .findings
            .iter()
            .filter(|f| f.severity.blocks())
            .map(Finding::key)
            .chain(
                self.coverage.iter().filter(|c| c.status.blocks()).map(|c| format!("{}|{:?}", c.criterion, c.status)),
            )
            .chain(open.map(|e| earlier(e.id.trim()).map_or_else(|| format!("{}|open", e.id), |f| f.key())))
            .collect();
        super::hash(&lines.into_iter().collect::<Vec<_>>().join("\n"))
    }

    /// What only a person or a real environment can still show, and what the
    /// auditor declared moot: the owner should see both, because neither was
    /// shown to work.
    pub fn not_verified(&self) -> Vec<String> {
        let unshown =
            self.coverage.iter().filter(|c| matches!(c.status, Coverage::ExternalPending | Coverage::NotApplicable));
        let unshown = unshown.map(|c| match c.status {
            Coverage::NotApplicable => format!("{} (not applicable): {}", c.criterion, c.evidence.trim()),
            _ => format!("{}: {}", c.criterion, c.evidence.trim()),
        });
        unshown.chain(self.limitations.clone()).collect()
    }
}

/// `AC-1` for the first acceptance criterion, and so on.
pub fn criterion_id(index: usize) -> String {
    format!("AC-{}", index + 1)
}

/// What an agent submits with `report_result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Report {
    Plan(Plan),
    Review(Review),
    Research(Research),
    /// The end of a piece of work. What changed is read from Git, not from here.
    Work(Work),
    /// Title and text of the pull request.
    PrText(PrText),
    Audit(Audit),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Research {
    pub summary: String,
    pub findings: Vec<String>,
    pub sources: Vec<String>,
    #[serde(default)]
    pub alternatives: Vec<String>,
    #[serde(default)]
    pub uncertainty: Vec<String>,
    #[serde(default)]
    pub recommendation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Work {
    pub summary: String,
    #[serde(default)]
    pub known_issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrText {
    pub title: String,
    pub body: String,
}

impl Report {
    pub fn kind(&self) -> &'static str {
        match self {
            Report::Plan(_) => "plan",
            Report::Review(_) => "review",
            Report::Research(_) => "research",
            Report::Work(_) => "work",
            Report::PrText(_) => "pr_text",
            Report::Audit(_) => "audit",
        }
    }

    /// How a report of this kind looks, for agents that do not see the
    /// definitions of the tools.
    pub fn example(kind: &str) -> &'static str {
        match kind {
            "plan" => {
                r#"{"kind": "plan", "problem": "", "design": "", "acceptance_criteria": [""], "assumptions": [""], "affected_files": [""], "alternatives": [""], "risks": [""], "test_plan": [""], "rollback": "", "dissent": [], "assignments": []}"#
            }
            "review" => {
                r#"{"kind": "review", "reviewed": "", "verdict": "approved or changes_requested", "findings": [{"severity": "blocker, major, minor or suggestion", "summary": "", "evidence": "", "path": "", "line": 1, "suggested_fix": ""}], "verification": ""}"#
            }
            "research" => {
                r#"{"kind": "research", "summary": "", "findings": [""], "sources": [""], "alternatives": [""], "uncertainty": [""], "recommendation": ""}"#
            }
            "pr_text" => r#"{"kind": "pr_text", "title": "", "body": ""}"#,
            "audit" => {
                r#"{"kind": "audit", "subject": "", "verdict": "approved or changes_requested", "coverage": [{"criterion": "AC-1", "status": "verified, gap, not_run, external_pending or not_applicable", "evidence": "", "checks": []}], "findings": [{"severity": "blocker, major, minor or suggestion", "summary": "", "evidence": "", "path": "", "line": 1, "suggested_fix": ""}], "prior_findings": [], "limitations": [""], "verification": ""}"#
            }
            _ => r#"{"kind": "work", "summary": "", "known_issues": []}"#,
        }
    }

    /// Says what is missing, in words the agent can act on.
    pub fn check(&self) -> Result<(), String> {
        match self {
            Report::Plan(p) => {
                needed("problem", &p.problem)?;
                needed("design", &p.design)?;
                limit("rollback", &p.rollback)?;
                if p.acceptance_criteria.is_empty() {
                    return Err("acceptance_criteria must not be empty".into());
                }
                for (name, list) in [
                    ("acceptance_criteria", &p.acceptance_criteria),
                    ("assumptions", &p.assumptions),
                    ("affected_files", &p.affected_files),
                    ("alternatives", &p.alternatives),
                    ("risks", &p.risks),
                    ("test_plan", &p.test_plan),
                    ("dissent", &p.dissent),
                ] {
                    items(name, list)?;
                }
                if p.assignments.len() > 6 {
                    return Err("at most 6 assignments".into());
                }
                p.assignments.iter().try_for_each(|a| needed("assignments.instructions", &a.instructions))?;
                let length = p.render().chars().count();
                if length > MAX_PLAN {
                    return Err(format!(
                        "the plan has {length} characters; the owner has to read all of it, so at most {MAX_PLAN}"
                    ));
                }
                Ok(())
            }
            Report::Review(r) => {
                needed("reviewed", &r.reviewed)?;
                limit("verification", &r.verification)?;
                findings(&r.findings)?;
                let blocking = r.findings.iter().any(|f| f.severity.blocks());
                if r.verdict == Verdict::ChangesRequested && !blocking {
                    return Err("changes_requested needs at least one finding of severity major or blocker; \
                                otherwise approve and list the rest as minor or suggestion"
                        .into());
                }
                Ok(())
            }
            Report::Research(r) => {
                needed("summary", &r.summary)?;
                limit("recommendation", &r.recommendation)?;
                if r.sources.is_empty() {
                    return Err("sources must not be empty: name files, commands or addresses".into());
                }
                for (name, list) in [
                    ("findings", &r.findings),
                    ("sources", &r.sources),
                    ("alternatives", &r.alternatives),
                    ("uncertainty", &r.uncertainty),
                ] {
                    items(name, list)?;
                }
                Ok(())
            }
            Report::Work(w) => {
                needed("summary", &w.summary)?;
                items("known_issues", &w.known_issues)
            }
            Report::Audit(a) => {
                needed("subject", &a.subject)?;
                limit("verification", &a.verification)?;
                findings(&a.findings)?;
                items("limitations", &a.limitations)?;
                if a.coverage.is_empty() {
                    return Err("coverage must name every acceptance criterion of the plan".into());
                }
                // Every open finding of the job has to fit, also after many rounds.
                if a.coverage.len() > MAX_ITEMS || a.prior_findings.len() > 10 * MAX_ITEMS {
                    return Err(format!("at most {MAX_ITEMS} criteria and {} earlier findings", 10 * MAX_ITEMS));
                }
                let mut seen = std::collections::BTreeSet::new();
                for c in &a.coverage {
                    needed("coverage.criterion", &c.criterion)?;
                    needed("coverage.evidence", &c.evidence)?;
                    items("coverage.checks", &c.checks)?;
                    if !seen.insert(c.criterion.trim()) {
                        return Err(format!("{} is covered twice", c.criterion.trim()));
                    }
                }
                let mut seen = std::collections::BTreeSet::new();
                for e in &a.prior_findings {
                    needed("prior_findings.id", &e.id)?;
                    needed("prior_findings.evidence", &e.evidence)?;
                    if !seen.insert(e.id.trim()) {
                        return Err(format!("{} has two dispositions", e.id.trim()));
                    }
                }
                if a.verdict == Verdict::ChangesRequested && a.blocking().next().is_none() {
                    return Err("changes_requested needs a finding of severity major or blocker, a criterion with \
                                status gap or not_run, or an earlier finding that is still_open; otherwise approve"
                        .into());
                }
                Ok(())
            }
            Report::PrText(t) => {
                needed("title", &t.title)?;
                needed("body", &t.body)?;
                if t.title.contains('\n') || t.title.chars().count() > 120 {
                    return Err("title must be one line of at most 120 characters".into());
                }
                if t.body.chars().count() > MAX_PR_TEXT {
                    return Err(format!("body must have at most {MAX_PR_TEXT} characters"));
                }
                Ok(())
            }
        }
    }
}

fn findings(list: &[Finding]) -> Result<(), String> {
    if list.len() > MAX_ITEMS {
        return Err(format!("at most {MAX_ITEMS} findings"));
    }
    for f in list {
        needed("findings.summary", &f.summary)?;
        needed("findings.evidence", &f.evidence)?;
        limit("findings.suggested_fix", f.suggested_fix.as_deref().unwrap_or_default())?;
        limit("findings.path", f.path.as_deref().unwrap_or_default())?;
    }
    Ok(())
}

fn limit(name: &str, text: &str) -> Result<(), String> {
    if text.chars().count() > MAX_TEXT { Err(format!("{name} is longer than {MAX_TEXT} characters")) } else { Ok(()) }
}

fn needed(name: &str, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    limit(name, text)
}

fn items(name: &str, list: &[String]) -> Result<(), String> {
    if list.len() > MAX_ITEMS {
        return Err(format!("{name} has more than {MAX_ITEMS} entries"));
    }
    list.iter().try_for_each(|text| limit(name, text))
}

// ---- for people and prompts ---------------------------------------------------

fn section(out: &mut String, title: &str, list: &[String]) {
    if !list.is_empty() {
        let _ = write!(out, "\n\n{title}:");
        for item in list {
            let _ = write!(out, "\n- {}", item.trim());
        }
    }
}

impl Plan {
    pub fn render(&self) -> String {
        let mut out = format!("{}\n\nDesign: {}", self.problem.trim(), self.design.trim());
        section(&mut out, "Acceptance criteria", &self.acceptance_criteria);
        section(&mut out, "Assumptions", &self.assumptions);
        section(&mut out, "Files", &self.affected_files);
        section(&mut out, "Alternatives", &self.alternatives);
        section(&mut out, "Risks", &self.risks);
        section(&mut out, "Tests", &self.test_plan);
        section(&mut out, "Not everyone agreed", &self.dissent);
        if !self.rollback.trim().is_empty() {
            let _ = write!(out, "\n\nRollback: {}", self.rollback.trim());
        }
        let part = |a: &Assignment| format!("{}: {}", a.target.label(), a.instructions);
        let who: Vec<String> = self.assignments.iter().map(part).collect();
        section(&mut out, "Work", &who);
        out
    }
}

impl Finding {
    pub fn render(&self) -> String {
        let severity = match self.severity {
            Severity::Suggestion => "suggestion",
            Severity::Minor => "minor",
            Severity::Major => "major",
            Severity::Blocker => "blocker",
        };
        let place = match (&self.path, self.line) {
            (Some(path), Some(line)) => format!(" {path}:{line}"),
            (Some(path), None) => format!(" {path}"),
            (None, _) => String::new(),
        };
        let fix = self.suggested_fix.as_deref().map(|f| format!(" Fix: {}", f.trim())).unwrap_or_default();
        format!("[{severity}]{place} {} Evidence: {}{fix}", self.summary.trim(), self.evidence.trim())
    }

    /// What makes two findings the same, whatever words their evidence uses.
    pub fn key(&self) -> String {
        format!("{}|{}", self.path.as_deref().unwrap_or_default(), self.summary.trim().to_lowercase())
    }
}

impl Review {
    pub fn render(&self) -> String {
        let verdict = if self.passes() { "No blocking findings" } else { "Changes requested" };
        let mut out = format!("{verdict}, reviewed {}.", clip(&self.reviewed, 12));
        section(&mut out, "Findings", &self.findings.iter().map(Finding::render).collect::<Vec<_>>());
        if !self.verification.trim().is_empty() {
            let _ = write!(out, "\n\nChecked: {}", self.verification.trim());
        }
        out
    }
}

impl Covered {
    pub fn render(&self) -> String {
        let checks =
            if self.checks.is_empty() { String::new() } else { format!(" (checks: {})", self.checks.join(", ")) };
        format!("{} {}: {}{checks}", self.criterion.trim(), self.status.label(), self.evidence.trim())
    }
}

impl Earlier {
    pub fn render(&self) -> String {
        format!("{} {}: {}", self.id.trim(), self.disposition.label(), self.evidence.trim())
    }
}

impl Audit {
    pub fn render(&self) -> String {
        let verdict = if self.passes() { "Audit passed" } else { "The audit found problems" };
        let mut out = format!("{verdict}, audited {}.", clip(&self.subject, 12));
        section(&mut out, "Criteria", &self.coverage.iter().map(Covered::render).collect::<Vec<_>>());
        section(&mut out, "Findings", &self.findings.iter().map(Finding::render).collect::<Vec<_>>());
        section(&mut out, "Earlier findings", &self.prior_findings.iter().map(Earlier::render).collect::<Vec<_>>());
        section(&mut out, "Could not check", &self.limitations);
        if !self.verification.trim().is_empty() {
            let _ = write!(out, "\n\nChecked: {}", self.verification.trim());
        }
        out
    }
}

impl Research {
    pub fn render(&self) -> String {
        let mut out = self.summary.trim().to_owned();
        section(&mut out, "Findings", &self.findings);
        section(&mut out, "Alternatives", &self.alternatives);
        section(&mut out, "Uncertain", &self.uncertainty);
        if !self.recommendation.trim().is_empty() {
            let _ = write!(out, "\n\nRecommendation: {}", self.recommendation.trim());
        }
        section(&mut out, "Sources", &self.sources);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn review(verdict: &str, severities: &[&str]) -> Review {
        let findings: Vec<_> = severities
            .iter()
            .map(|s| json!({ "severity": s, "summary": "Race", "evidence": "src/a.rs:4", "path": "src/a.rs" }))
            .collect();
        serde_json::from_value(json!({ "reviewed": "abc", "verdict": verdict, "findings": findings })).unwrap()
    }

    #[test]
    fn an_approval_with_a_major_finding_does_not_pass() {
        assert!(review("approved", &[]).passes());
        assert!(review("approved", &["minor", "suggestion"]).passes());
        assert!(!review("approved", &["major"]).passes());
        assert!(!review("changes_requested", &["blocker"]).passes());
    }

    #[test]
    fn a_rejection_has_to_say_what_blocks() {
        let empty = Report::Review(review("changes_requested", &["minor"]));
        assert!(empty.check().unwrap_err().contains("major or blocker"));
        assert!(Report::Review(review("changes_requested", &["major"])).check().is_ok());
    }

    #[test]
    fn a_plan_is_shown_to_the_last_word_or_refused() {
        let plan = |length: usize| {
            let work = json!([{ "target": "codex", "instructions": format!("{}end", "x".repeat(length)) }]);
            let plan = json!({ "problem": "p", "design": "d", "acceptance_criteria": ["c"], "assignments": work });
            serde_json::from_value::<Plan>(plan).unwrap()
        };
        assert!(plan(5_000).render().ends_with("xend"));
        assert!(Report::Plan(plan(5_000)).check().is_ok());
        let long = Plan { design: "y".repeat(7_000), ..plan(5_000) };
        assert!(Report::Plan(long).check().unwrap_err().contains("the owner has to read all of it"));
        let text = |body: &str| Report::PrText(PrText { title: "t".into(), body: body.into() });
        assert!(text("b").check().is_ok() && text(&"b".repeat(MAX_PR_TEXT + 1)).check().is_err());
    }

    #[test]
    fn the_same_complaint_has_the_same_fingerprint() {
        let mut other = review("changes_requested", &["major"]);
        assert_eq!(other.fingerprint(), review("changes_requested", &["blocker", "minor"]).fingerprint());
        other.findings[0].summary = "Something else".into();
        assert_ne!(other.fingerprint(), review("changes_requested", &["major"]).fingerprint());
    }

    #[test]
    fn unknown_fields_and_missing_parts_are_refused() {
        let parse = |v| serde_json::from_value::<Report>(v);
        let extra = json!({ "kind": "work", "summary": "done", "tests_passed": true });
        assert!(parse(extra).is_err(), "a claim nobody checks must not look accepted");
        let plan = json!({ "kind": "plan", "problem": "p", "design": "d", "acceptance_criteria": [] });
        assert!(parse(plan).unwrap().check().unwrap_err().contains("acceptance_criteria"));
        let research = json!({ "kind": "research", "summary": "s", "findings": ["f"], "sources": [] });
        assert!(parse(research).unwrap().check().unwrap_err().contains("sources"));
    }

    fn audit(verdict: &str, statuses: &[&str], severities: &[&str], earlier: &[&str]) -> Audit {
        let coverage: Vec<_> = statuses
            .iter()
            .enumerate()
            .map(|(i, s)| json!({ "criterion": criterion_id(i), "status": s, "evidence": "tests/a.rs:3" }))
            .collect();
        let findings: Vec<_> =
            severities.iter().map(|s| json!({ "severity": s, "summary": "Race", "evidence": "src/a.rs:4" })).collect();
        let prior: Vec<_> = earlier
            .iter()
            .enumerate()
            .map(|(i, d)| json!({ "id": format!("F-{}", i + 1), "disposition": d, "evidence": "src/a.rs:9" }))
            .collect();
        let audit = json!({
            "subject": "abc:1", "verdict": verdict, "coverage": coverage, "findings": findings, "prior_findings": prior,
        });
        serde_json::from_value(audit).unwrap()
    }

    #[test]
    fn an_audit_passes_only_without_anything_that_blocks() {
        assert!(
            audit("approved", &["verified", "external_pending", "not_applicable"], &["minor"], &["fixed"]).passes()
        );
        for blocked in [
            audit("approved", &["verified", "gap"], &[], &[]),
            audit("approved", &["not_run"], &[], &[]),
            audit("approved", &["verified"], &["major"], &[]),
            audit("approved", &["verified"], &[], &["fixed", "still_open"]),
            audit("changes_requested", &["gap"], &[], &[]),
        ] {
            assert!(!blocked.passes(), "{blocked:?}");
            assert!(blocked.blocking().next().is_some());
        }
        let pending = audit("approved", &["verified", "external_pending", "not_applicable"], &[], &[]);
        assert_eq!(pending.not_verified(), ["AC-2: tests/a.rs:3", "AC-3 (not applicable): tests/a.rs:3"]);
    }

    #[test]
    fn an_audit_has_to_be_complete_and_consistent() {
        let check = |a: Audit| Report::Audit(a).check();
        assert!(check(audit("approved", &["verified"], &[], &[])).is_ok());
        let unfounded = check(audit("changes_requested", &["verified", "external_pending"], &["minor"], &[]));
        assert!(unfounded.unwrap_err().contains("otherwise approve"));
        assert!(check(audit("approved", &[], &[], &[])).unwrap_err().contains("every acceptance criterion"));
        let mut twice = audit("approved", &["verified", "verified"], &[], &[]);
        twice.coverage[1].criterion = " AC-1".into();
        assert!(check(twice).unwrap_err().contains("covered twice"));
        let mut twice = audit("approved", &["verified"], &[], &["fixed", "fixed"]);
        twice.prior_findings[1].id = "F-1".into();
        assert!(check(twice).unwrap_err().contains("two dispositions"));
        let mut bare = audit("approved", &["verified"], &[], &[]);
        bare.coverage[0].evidence = " ".into();
        assert!(check(bare).unwrap_err().contains("coverage.evidence"));
        let claim =
            json!({ "kind": "audit", "subject": "a", "verdict": "approved", "coverage": [], "tests_passed": true });
        assert!(serde_json::from_value::<Report>(claim).is_err(), "a claim nobody checks is refused");
        let exit = json!({ "criterion": "AC-1", "status": "verified", "evidence": "e", "exit_code": 0 });
        let forged = json!({ "kind": "audit", "subject": "a", "verdict": "approved", "coverage": [exit] });
        assert!(serde_json::from_value::<Report>(forged).is_err(), "an agent cannot hand in an exit code");
    }

    #[test]
    fn the_same_audit_has_the_same_fingerprint() {
        let nothing = |_: &str| None;
        let one = audit("changes_requested", &["gap", "verified"], &["major"], &["still_open"]);
        let mut other = one.clone();
        other.coverage[0].evidence = "said differently".into();
        other.verification = "more".into();
        assert_eq!(one.fingerprint(nothing), other.fingerprint(nothing));
        other.coverage[1].status = Coverage::NotRun;
        assert_ne!(one.fingerprint(nothing), other.fingerprint(nothing));
        // A finding marked as still open is the same as the finding reported again.
        let first = audit("changes_requested", &["verified"], &["major"], &[]);
        let marked = audit("changes_requested", &["verified"], &[], &["still_open"]);
        let race = |id: &str| (id == "F-1").then(|| first.findings[0].clone());
        assert_eq!(first.fingerprint(nothing), marked.fingerprint(race));
        assert_ne!(first.fingerprint(nothing), marked.fingerprint(nothing));
        let both = audit("changes_requested", &["verified"], &["major"], &["still_open"]);
        assert_eq!(first.fingerprint(nothing), both.fingerprint(race), "reported again and marked open");
    }

    #[test]
    fn the_examples_have_the_right_shape() {
        for kind in ["plan", "review", "research", "pr_text", "work", "audit"] {
            let example = Report::example(kind)
                .replace("approved or changes_requested", "approved")
                .replace("blocker, major, minor or suggestion", "major")
                .replace("verified, gap, not_run, external_pending or not_applicable", "verified")
                .replace("fixed, still_open or invalid", "fixed");
            let report: Report = serde_json::from_str(&example).expect(kind);
            assert_eq!(report.kind(), kind);
        }
    }

    #[test]
    fn files_outside_the_plan_are_found() {
        let plan = |named: &[&str]| Plan {
            affected_files: named.iter().map(|s| (*s).to_owned()).collect(),
            ..serde_json::from_str(r#"{"problem":"p","design":"d","acceptance_criteria":["a"]}"#).unwrap()
        };
        let files = ["src/a.rs", "src/ab.rs", "docs/x/y.md", "Cargo.lock"].map(str::to_owned);
        assert_eq!(plan(&["`src/a.rs`: add a key", "./docs/"]).unnamed(&files), ["src/ab.rs", "Cargo.lock"]);
        assert!(plan(&[]).unnamed(&files).is_empty());
    }
}
