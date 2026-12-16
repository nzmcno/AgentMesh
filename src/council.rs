//! Decision rules: independent proposals, critique, then a vote on one exact
//! text. Pure state, no I/O; stored as JSON in the root task.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

use crate::actions::Choice;

/// One participant's vote. `None` means the turn ended without a valid vote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ballot {
    pub choice: Option<Choice>,
    #[serde(default)]
    pub rationale: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Tally {
    pub approvals: Vec<String>,
    pub objections: Vec<String>,
    pub abstentions: Vec<String>,
    pub missing: Vec<String>,
}

impl Tally {
    /// Everyone has to agree. An abstention or a missing vote is not agreement,
    /// so it goes to the owner like an objection does.
    pub fn approved(&self) -> bool {
        !self.approvals.is_empty()
            && self.objections.is_empty()
            && self.abstentions.is_empty()
            && self.missing.is_empty()
    }
}

/// `None` while someone still has to vote.
pub fn tally(voters: &[String], votes: &BTreeMap<String, Ballot>) -> Option<Tally> {
    let mut out = Tally::default();
    for voter in voters {
        let list = match votes.get(voter)?.choice {
            Some(Choice::Approve) => &mut out.approvals,
            Some(Choice::Object) => &mut out.objections,
            Some(Choice::Abstain) => &mut out.abstentions,
            None => &mut out.missing,
        };
        list.push(voter.clone());
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Propose,
    Critique,
    Vote,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Council {
    pub participants: Vec<String>,
    pub phase: Phase,
    /// 1 is the round of independent proposals.
    pub round: i64,
    pub waiting: BTreeSet<String>,
    /// Current text per author.
    pub proposals: BTreeMap<String, String>,
    /// Latest critique per author.
    pub critiques: BTreeMap<String, String>,
    /// Who prefers whose proposal in this round.
    pub preferences: BTreeMap<String, String>,
    /// A revision offered together with an objection.
    pub counter: Option<(String, String)>,
}

#[derive(Debug, PartialEq)]
pub enum Next {
    /// Others are still working.
    Wait,
    Critique,
    /// Vote on this author's proposal.
    Vote {
        author: String,
    },
    /// Nothing to decide on.
    NoProposals,
}

impl Council {
    pub fn new(participants: Vec<String>) -> Self {
        Self {
            waiting: participants.iter().cloned().collect(),
            participants,
            phase: Phase::Propose,
            round: 1,
            proposals: BTreeMap::new(),
            critiques: BTreeMap::new(),
            preferences: BTreeMap::new(),
            counter: None,
        }
    }

    /// Proposals in an order that hides who wrote them: label and author. The
    /// order is stable within a task and differs between tasks.
    pub fn labelled(&self, root_id: &str) -> Vec<(String, String)> {
        let mut authors: Vec<&String> = self.proposals.keys().collect();
        authors.sort_by_key(|a| Sha256::digest(format!("{root_id}/{a}")).to_vec());
        authors.into_iter().zip('A'..='Z').map(|(author, label)| (label.to_string(), author.clone())).collect()
    }

    /// A participant's turn in the propose or critique phase is over, with or
    /// without a result.
    pub fn done(&mut self, agent: &str, root_id: &str, max_rounds: i64) -> Next {
        self.waiting.remove(agent);
        if !self.waiting.is_empty() {
            return Next::Wait;
        }
        if self.proposals.is_empty() {
            return Next::NoProposals;
        }
        let (leader, votes) = self.leader(root_id);
        let majority = votes * 2 > self.participants.len();
        if self.phase == Phase::Critique && (majority || self.round >= max_rounds) {
            self.phase = Phase::Vote;
            return Next::Vote { author: leader };
        }
        self.phase = Phase::Critique;
        self.round += 1;
        self.preferences.clear();
        self.waiting = self.participants.iter().cloned().collect();
        Next::Critique
    }

    /// The most preferred proposal; ties go to the first label.
    fn leader(&self, root_id: &str) -> (String, usize) {
        let mut best = (String::new(), 0);
        for (_, author) in self.labelled(root_id) {
            let votes = self.preferences.values().filter(|p| **p == author).count();
            if best.0.is_empty() || votes > best.1 {
                best = (author, votes);
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    fn votes(list: &[(&str, Option<Choice>)]) -> BTreeMap<String, Ballot> {
        list.iter()
            .map(|(who, choice)| (who.to_string(), Ballot { choice: *choice, rationale: String::new() }))
            .collect()
    }

    #[test]
    fn only_unanimous_approval_passes() {
        use Choice::*;
        let who = names(&["a", "b"]);
        assert_eq!(tally(&who, &votes(&[("a", Some(Approve))])), None, "b has not voted");
        assert!(tally(&who, &votes(&[("a", Some(Approve)), ("b", Some(Approve))])).unwrap().approved());
        for other in [Some(Object), Some(Abstain), None] {
            let t = tally(&who, &votes(&[("a", Some(Approve)), ("b", other)])).unwrap();
            assert!(!t.approved(), "{other:?}");
        }
        assert!(!tally(&[], &BTreeMap::new()).unwrap().approved(), "nobody is not everybody");
    }

    #[test]
    fn a_clear_preference_goes_straight_to_the_vote() {
        let mut c = Council::new(names(&["a", "b", "c"]));
        c.proposals = [("a", "use A"), ("b", "use B")].map(|(k, v)| (k.into(), v.into())).into();
        assert_eq!(c.done("a", "r", 3), Next::Wait);
        assert_eq!(c.done("b", "r", 3), Next::Wait);
        assert_eq!(c.done("c", "r", 3), Next::Critique, "c failed, the others go on");
        c.preferences = [("a", "b"), ("b", "b"), ("c", "a")].map(|(k, v)| (k.into(), v.into())).into();
        c.done("a", "r", 3);
        c.done("b", "r", 3);
        assert_eq!(c.done("c", "r", 3), Next::Vote { author: "b".into() });
    }

    #[test]
    fn no_majority_means_another_round_but_never_more_than_allowed() {
        let mut c = Council::new(names(&["a", "b"]));
        c.proposals = [("a", "A"), ("b", "B")].map(|(k, v)| (k.into(), v.into())).into();
        c.done("a", "r", 3);
        assert_eq!(c.done("b", "r", 3), Next::Critique);
        c.done("a", "r", 3);
        assert_eq!(c.done("b", "r", 3), Next::Critique);
        assert_eq!(c.round, 3);
        c.done("a", "r", 3);
        assert!(matches!(c.done("b", "r", 3), Next::Vote { .. }));
    }

    #[test]
    fn nobody_proposing_ends_the_council() {
        let mut c = Council::new(names(&["a"]));
        assert_eq!(c.done("a", "r", 3), Next::NoProposals);
    }
}
