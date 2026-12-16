//! The plan's collaboration scenarios, with scripted agents and no I/O.

use std::collections::BTreeSet;

use super::*;
use crate::store::in_memory;
use crate::workspace::{Commit, Done, Job as GitJob, Worktree};

pub(super) const CHAT: i64 = -1001234567890;

pub(super) struct Sim {
    pub(super) c: Connection,
    pub(super) env: Env,
    next_id: i32,
    pub(super) turns: Vec<(String, Kind)>,
    pub(super) prompts: Vec<(String, Kind, String)>,
    pub(super) effects: Vec<Effect>,
    /// Branches whose next merge ends in a conflict.
    pub(super) conflicts: BTreeSet<String>,
    _dir: tempfile::TempDir,
}

impl Sim {
    pub(super) fn new(extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("demo")).unwrap();
        let agent = |name: &str| {
            format!("[agents.{name}]\ncommand = \"{name}-cli\"\nprotocol = \"acp\"\nbot_token_env = \"{name}_T\"\n")
        };
        let names = ["claude", "codex", "agy", "opencode"];
        let text = format!(
            "{extra}\n[telegram]\nchat_id = {CHAT}\nowner_ids = [1]\nreceiver = \"claude\"\n{}\n\
             [projects.demo]\npath = \"demo\"\nwritable = true\n",
            names.map(agent).concat()
        );
        let env = Env {
            cfg: Arc::new(Config::parse(&text, dir.path()).unwrap()),
            available: names.map(String::from).to_vec(),
            usernames: [("can_codex_bot".to_string(), "codex".to_string())].into(),
        };
        Self {
            c: in_memory(),
            env,
            next_id: 1,
            turns: vec![],
            prompts: vec![],
            effects: vec![],
            conflicts: BTreeSet::new(),
            _dir: dir,
        }
    }

    pub(super) fn flow<R>(&mut self, f: impl FnOnce(&mut Flow<'_>) -> Result<R>) -> R {
        let tx = self.c.unchecked_transaction().unwrap();
        let mut flow = Flow::new(&tx, &self.env);
        let out = f(&mut flow).unwrap();
        self.effects.append(&mut flow.effects);
        tx.commit().unwrap();
        out
    }

    pub(super) fn inbound(&mut self, text: &str) -> Inbound {
        self.next_id += 1;
        Inbound {
            chat_id: CHAT,
            topic_id: None,
            message_id: self.next_id,
            reply_to: None,
            forwarded: false,
            text: text.into(),
        }
    }

    pub(super) fn say(&mut self, text: &str) {
        let m = self.inbound(text);
        self.flow(|f| f.owner_message(&m, ""));
    }

    /// Start the next waiting turn, if any.
    pub(super) fn start(&mut self) -> Option<(TurnInfo, Box<Job>)> {
        loop {
            let queue = self.flow(|f| f.queue());
            let (first, folder) = queue.first()?;
            let batch = batch(&queue, first, folder);
            let info = TurnInfo::from_queue(&batch).unwrap();
            match self.flow(|f| f.prepare(&batch)) {
                Prepared::Run(job) => {
                    let kind = info.trigger().kind;
                    self.turns.push((info.agent.clone(), kind));
                    self.prompts.push((info.agent.clone(), kind, job.prompt.clone()));
                    return Some((info, job));
                }
                Prepared::OutOfBudget(why) => self.flow(|f| f.out_of_budget(&info.root_id, why)),
                Prepared::Refused(why) => self.flow(|f| f.turn_failed(&info, why, DeliveryState::Failed)),
                Prepared::Gone => {}
            }
        }
    }

    /// Run until nobody has anything to do. `script` gives each agent's reply.
    pub(super) fn run(&mut self, mut script: impl FnMut(&str, Kind, &str) -> String) {
        loop {
            self.git();
            let Some((info, job)) = self.start() else { return };
            let reply = script(&info.agent, info.trigger().kind, &job.prompt);
            self.flow(|f| f.turn_succeeded(&info, &reply));
            assert!(self.turns.len() < 500, "does not terminate");
        }
    }

    /// Folder of a part, or of the shared branch, as the fake Git makes it.
    pub(super) fn folder(&self, part: &str) -> PathBuf {
        let root = self.c.query_row("SELECT id FROM tasks ORDER BY rowid DESC LIMIT 1", [], |r| r.get::<_, String>(0));
        PathBuf::from(format!("/w/team/{}{part}", short(&root.unwrap())))
    }

    /// Do what Git would do, until there is nothing left to do. Returns the jobs.
    pub(super) fn git(&mut self) -> Vec<String> {
        let mut done = vec![];
        while let Some(i) = self.effects.iter().position(|e| matches!(e, Effect::Git { .. })) {
            let Effect::Git { root, part, job } = self.effects.remove(i) else { unreachable!() };
            let result = match *job {
                GitJob::Create { branch, base, .. } => {
                    done.push(format!("create {}", part.as_deref().unwrap_or("shared")));
                    assert_eq!(base.is_some(), part.is_some(), "a part starts from the shared branch");
                    let path = PathBuf::from(format!("/w/{branch}"));
                    Done::Created(Worktree { path, branch, base: "b".repeat(40), owner_had_changes: true })
                }
                GitJob::Commit { .. } => {
                    done.push(format!("commit {}", part.as_deref().unwrap()));
                    Done::Committed(Commit { head: Some("c".repeat(40)), stat: " a.rs | 1 +".into() })
                }
                GitJob::Merge { part: tree, .. } => {
                    done.push(format!("merge {}", part.as_deref().unwrap()));
                    match self.conflicts.remove(&tree.branch) {
                        true => Done::Conflict(vec!["a.rs".into()]),
                        false => Done::Merged,
                    }
                }
            };
            self.flow(|f| f.git_done(&root, part.as_deref(), Ok(result)));
        }
        done
    }

    pub(super) fn posts(&self) -> Vec<(String, String)> {
        self.posts_in("%")
    }

    pub(super) fn posts_in(&self, room: &str) -> Vec<(String, String)> {
        let sql = "SELECT m.sender, m.body FROM deliveries d JOIN messages m ON m.id = d.message_id
                   WHERE d.channel = 'telegram' AND d.room LIKE ?1 ORDER BY d.id";
        let mut stmt = self.c.prepare(sql).unwrap();
        stmt.query_map([room], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    pub(super) fn posted(&self, needle: &str) -> bool {
        self.posts().iter().any(|(_, body)| body.contains(needle))
    }

    pub(super) fn running(&self) -> usize {
        store::running_roots(&self.c, None).unwrap().len()
    }
}

pub(super) fn act(text: &str, actions: &str) -> String {
    format!("{text}\n```team\n[{actions}]\n```")
}

pub(super) fn vote(choice: &str, version: i64) -> String {
    act(
        "My vote.",
        &format!(
            r#"{{"type":"vote","decision_id":"D1","version":{version},"choice":"{choice}","rationale":"because"}}"#
        ),
    )
}

#[test]
fn one_message_gives_each_named_agent_exactly_one_turn() {
    let mut s = Sim::new("");
    s.say("@codex and @CLAUDE: what is this project? mail me at me@agy.example");
    s.run(|agent, _, _| format!("{agent} here"));
    assert_eq!(s.turns, [("codex".to_string(), Kind::User), ("claude".to_string(), Kind::User)]);
    assert_eq!(s.posts(), [("codex".into(), "codex here".into()), ("claude".into(), "claude here".into())]);
    assert_eq!(s.running(), 0);

    s.turns.clear();
    s.say("@can_codex_bot hello");
    s.say("and who answers this?");
    s.run(|_, _, _| "ok".into());
    assert_eq!(s.turns.len(), 1, "the second message joined the running task");

    s.say("@all hi");
    s.run(|_, _, _| "ok".into());
    assert_eq!(s.turns.len(), 5);
}

#[test]
fn the_same_telegram_message_is_handled_once() {
    let mut s = Sim::new("");
    let m = s.inbound("@codex hi");
    for _ in 0..4 {
        s.flow(|f| f.owner_message(&m, ""));
    }
    s.run(|_, _, _| "ok".into());
    assert_eq!(s.turns.len(), 1);
}

#[test]
fn an_agent_asks_another_and_gets_the_answer() {
    let mut s = Sim::new("");
    s.say("@claude is the lock fair?");
    s.run(|agent, kind, prompt| match (agent, kind) {
        ("claude", Kind::User) => act("I will ask.", r#"{"type":"send_message","to":["codex"],"text":"Is it FIFO?"}"#),
        ("codex", Kind::Question) => {
            assert!(prompt.contains("from=\"claude\"") && prompt.contains("Is it FIFO?"));
            "No, it is not.".into()
        }
        ("claude", Kind::Answer) => {
            assert!(prompt.contains("from=\"codex\"") && prompt.contains("No, it is not."));
            "Then it is unfair.".into()
        }
        other => panic!("unexpected turn {other:?}"),
    });
    assert_eq!(s.turns.len(), 3);
    let texts: Vec<String> = s.posts().into_iter().map(|(who, text)| format!("{who}: {text}")).collect();
    assert_eq!(
        texts,
        ["claude: I will ask.", "claude: Is it FIFO?", "codex: No, it is not.", "claude: Then it is unfair.",]
    );
    assert_eq!(s.running(), 0);
}

#[test]
fn answers_to_a_broadcast_arrive_in_one_turn() {
    let mut s = Sim::new("");
    s.say("@claude ask everyone");
    s.run(|agent, kind, prompt| match kind {
        Kind::User => act("", r#"{"type":"broadcast","text":"Opinions?"}"#),
        Kind::Question => format!("{agent} says yes"),
        _ => {
            for who in ["codex", "agy", "opencode"] {
                assert!(prompt.contains(&format!("{who} says yes")));
            }
            "Everyone agrees.".into()
        }
    });
    assert_eq!(s.turns.len(), 5);
}

#[test]
fn endless_broadcasting_hits_the_budget() {
    let mut s = Sim::new("[limits]\nmax_turns = 10\nmax_generation = 100");
    s.say("@all go");
    let mut n = 0;
    s.run(|_, _, _| {
        n += 1;
        act("more", &format!(r#"{{"type":"broadcast","text":"message {n}"}}"#))
    });
    assert_eq!(s.turns.len(), 10);
    assert!(s.posted("turn limit reached"));
    assert!(matches!(s.effects.last(), Some(Effect::CancelTurns { .. })));
    assert_eq!((s.running(), store::queued_turns(&s.c).unwrap()), (0, 0));
}

#[test]
fn repeated_and_too_deep_messages_are_dropped() {
    let mut s = Sim::new("[limits]\nmax_turns = 100\nmax_generation = 4");
    s.say("@claude go");
    s.run(|agent, _, _| {
        let other = if agent == "claude" { "codex" } else { "claude" };
        act("again", &format!(r#"{{"type":"send_message","to":["{other}"],"text":"Ping  PING"}}"#))
    });
    assert!(s.posted("Dropped a repeated message"));
    assert!(s.turns.len() < 10, "{:?}", s.turns);

    let mut s = Sim::new("[limits]\nmax_turns = 100\nmax_generation = 4");
    s.say("@claude go");
    let mut n = 0;
    s.run(|agent, _, _| {
        n += 1;
        let other = if agent == "claude" { "codex" } else { "claude" };
        act("again", &format!(r#"{{"type":"send_message","to":["{other}"],"text":"ping {n}"}}"#))
    });
    assert!(s.posted("the limit is 4"));
    assert!(s.turns.len() < 60, "{}", s.turns.len());
}

#[test]
fn delegation_shares_the_budget_and_is_limited() {
    let mut s = Sim::new("[limits]\nmax_delegations = 1");
    s.say("@claude research this");
    let mut first = true;
    s.run(|_, kind, _| match kind {
        Kind::User => act(
            "On it.",
            r#"{"type":"delegate_task","to":"agy","description":"Read the docs"},
                                        {"type":"delegate_task","to":"codex","description":"Read the code"}"#,
        ),
        Kind::Delegation => {
            first = false;
            "The docs say 42.".into()
        }
        _ => "Summary: 42.".into(),
    });
    assert!(!first);
    assert_eq!(s.turns.len(), 3);
    assert!(s.posted("delegation limit"));
    let used: i64 = s.c.query_row("SELECT turns_used FROM tasks WHERE id = root_id", [], |r| r.get(0)).unwrap();
    assert_eq!(used, 3, "the child's turn counts for the root");
    let child: String =
        s.c.query_row("SELECT state || ': ' || result FROM tasks WHERE id <> root_id", [], |r| r.get(0)).unwrap();
    assert_eq!(child, "completed: The docs say 42.");
}

#[test]
fn peers_are_unreachable_outside_auto_mode() {
    let mut s = Sim::new("");
    s.say("/mode parallel");
    s.say("@claude @codex go");
    s.run(|_, _, _| act("hm", r#"{"type":"broadcast","text":"let us debate"}"#));
    assert_eq!(s.turns.len(), 2);
    assert!(s.posted("do not contact each other in parallel mode"));
}

#[test]
fn a_council_proposes_independently_and_agrees() {
    let mut s = Sim::new("");
    s.say("/debate Which database?");
    s.run(|agent, kind, prompt| match kind {
        Kind::ProposalRequest => {
            assert!(!prompt.contains("idea of"), "saw another proposal: {prompt}");
            format!("idea of {agent}")
        }
        Kind::CritiqueRequest => {
            let at = prompt.find("idea of codex").unwrap();
            let label = prompt[..at].rsplit("--- Proposal ").next().unwrap().chars().next().unwrap();
            assert_eq!(prompt.matches("(yours)").count(), 1);
            assert!(!prompt.contains("from=\"codex\""), "authors stay hidden");
            act("Good one.", &format!(r#"{{"type":"prefer","option":"{label}"}}"#))
        }
        Kind::VoteRequest => {
            assert!(prompt.contains("idea of codex") && prompt.contains("Decision D1, version 1"));
            vote("approve", 1)
        }
        other => panic!("{other}"),
    });
    assert_eq!(s.turns.len(), 12);
    assert!(s.posted("D1 v1 approved by claude, codex, agy, opencode"));
    let d = &store::list_decisions(&s.c, "demo", 9).unwrap()[0];
    assert_eq!((d.status, d.proposal.as_str(), d.votes.len()), (DecisionStatus::Approved, "idea of codex", 4));
    assert_eq!(s.running(), 0);
}

#[test]
fn an_objection_goes_to_the_owner() {
    let mut s = Sim::new("");
    s.say("/debate @claude @codex Which database?");
    s.run(|agent, kind, _| match kind {
        Kind::VoteRequest if agent == "codex" => vote("object", 1),
        Kind::VoteRequest => vote("approve", 1),
        Kind::CritiqueRequest => act("ok", r#"{"type":"prefer","option":"A"}"#),
        _ => format!("idea of {agent}"),
    });
    assert!(s.posted("No agreement on D1 v1. Your call."));
    assert!(s.posted("codex: object – because"));
    assert_eq!(store::list_decisions(&s.c, "demo", 9).unwrap()[0].status, DecisionStatus::Unresolved);
}

#[test]
fn a_changed_proposal_needs_new_votes() {
    let mut s = Sim::new("");
    s.say("/debate @claude @codex Which database?");
    s.run(|agent, kind, prompt| match kind {
        Kind::VoteRequest if prompt.contains("version 2") => {
            assert!(prompt.contains("SQLite with WAL"));
            vote("approve", if agent == "claude" { 1 } else { 2 })
        }
        Kind::VoteRequest if agent == "codex" => act(
            "No.",
            r#"{"type":"vote","decision_id":"D1","version":1,"choice":"object","rationale":"needs WAL"},
               {"type":"propose_decision","proposal":"SQLite with WAL"}"#,
        ),
        Kind::VoteRequest => vote("approve", 1),
        Kind::CritiqueRequest => act("ok", r#"{"type":"prefer","option":"A"}"#),
        _ => format!("idea of {agent}"),
    });
    let d = &store::list_decisions(&s.c, "demo", 9).unwrap()[0];
    assert_eq!((d.version, d.status), (2, DecisionStatus::Unresolved));
    assert_eq!(d.votes["claude"].choice, None, "a vote for version 1 does not count for version 2");
    assert_eq!(d.votes["codex"].choice, Some(Choice::Approve));
}

#[test]
fn a_failing_participant_does_not_block_the_council() {
    let mut s = Sim::new("");
    s.say("/debate @claude @codex @agy Which?");
    while let Some((info, _)) = s.start() {
        let kind = info.trigger().kind;
        if info.agent == "agy" {
            s.flow(|f| f.turn_failed(&info, "hit a usage limit", DeliveryState::Failed));
            continue;
        }
        let reply = match kind {
            Kind::ProposalRequest => "idea".into(),
            Kind::CritiqueRequest => act("ok", r#"{"type":"prefer","option":"A"}"#),
            _ => vote("approve", 1),
        };
        s.flow(|f| f.turn_succeeded(&info, &reply));
    }
    assert!(s.posted("agy hit a usage limit"));
    assert!(s.posted("No agreement on D1 v1"), "a missing vote is not consent");
    assert_eq!(s.running(), 0);
}

#[test]
fn agents_can_call_a_vote_in_auto_mode() {
    let mut s = Sim::new("");
    s.say("@claude settle it");
    s.run(|_, kind, prompt| match kind {
        Kind::User => act("Proposal.", r#"{"type":"propose_decision","proposal":"Use tabs","rationale":"width"}"#),
        Kind::VoteRequest => vote("approve", 1),
        Kind::Answer => {
            assert!(prompt.contains("D1 v1 approved"));
            "Settled.".into()
        }
        other => panic!("{other}"),
    });
    assert_eq!(s.turns.len(), 5);
    assert_eq!(s.running(), 0);
}

#[test]
fn stop_cancels_waiting_turns_and_silences_running_ones() {
    let mut s = Sim::new("");
    s.say("@all go");
    let (info, _) = s.start().unwrap();
    s.say("/stop");
    assert!(matches!(&s.effects[..], [Effect::CancelTurns { root }] if *root == info.root_id));
    assert!(s.start().is_none());
    let before = s.posts().len();
    s.flow(|f| f.turn_succeeded(&info, "too late"));
    s.flow(|f| f.turn_failed(&info, "was cancelled", DeliveryState::Cancelled));
    assert_eq!(s.posts().len(), before);
}

#[test]
fn owner_remarks_bind_the_rest_of_the_task() {
    let mut s = Sim::new("");
    s.say("@claude @codex plan it");
    let (info, job) = s.start().unwrap();
    assert!(!job.prompt.contains("Redis"));
    s.say("Good. Do not add Redis.");
    assert!(s.posted("Added to the running task"));
    let (_, job) = s.start().unwrap();
    assert!(job.prompt.contains("binding") && job.prompt.contains("Do not add Redis."));
    s.flow(|f| f.turn_succeeded(&info, "ok"));
}

#[test]
fn a_restart_does_not_repeat_a_running_turn() {
    let mut s = Sim::new("");
    s.say("@claude @codex go");
    let (info, _) = s.start().unwrap();
    s.flow(|f| f.recover());
    assert!(s.posted("was interrupted by a restart"));
    s.run(|_, _, _| "ok".into());
    assert_eq!(s.turns.len(), 2, "{} ran once, the waiting agent still ran", info.agent);
    assert_eq!(s.running(), 0);
}

#[test]
fn implementation_is_reviewed_fixed_and_left_unmerged() {
    let mut s = Sim::new("");
    s.say("/implement @codex @opencode add a limit");
    s.git();
    assert!(s.posted("Your uncommitted changes are not included"));

    for round in 1..=2 {
        let (info, job) = s.start().unwrap();
        assert_eq!((info.agent.as_str(), job.access), ("codex", Access::Write));
        assert_eq!(job.workspace, s.folder(""));
        assert!(job.prompt.contains("add a limit") && !job.prompt.contains("/implement"));
        assert_eq!(job.prompt.contains("off by one"), round == 2);
        s.flow(|f| f.turn_succeeded(&info, "done, tests pass"));
        s.git();

        let (info, job) = s.start().unwrap();
        assert_eq!((info.agent.as_str(), job.access), ("opencode", Access::ReadOnly));
        assert!(job.prompt.contains("git diff"));
        let verdict = if round == 1 { "changes" } else { "approve" };
        let action = format!(r#"{{"type":"review","verdict":"{verdict}","comments":"off by one"}}"#);
        s.flow(|f| f.turn_succeeded(&info, &act("Read it.", &action)));
    }
    assert!(s.posted("approved by opencode"));
    assert!(s.posted("Nothing was merged into your branch or pushed"));
    assert_eq!(s.running(), 0);
}

#[test]
fn writing_needs_permission_from_the_config() {
    let mut s = Sim::new("");
    Arc::get_mut(&mut s.env.cfg).unwrap().projects.get_mut("demo").unwrap().writable = false;
    s.say("/implement @codex add it");
    assert!(s.effects.is_empty() && s.posted("is read-only"));
    s.say("@codex please edit the files");
    let (_, job) = s.start().unwrap();
    assert_eq!(job.access, Access::ReadOnly);
}

#[test]
fn pause_new_and_memory_commands() {
    let mut s = Sim::new("");
    s.say("/pause");
    assert!(matches!(s.effects.pop(), Some(Effect::Paused(true))));
    s.flow(|f| f.recover());
    assert!(matches!(s.effects.pop(), Some(Effect::Paused(true))), "pause survives a restart");

    s.say("@codex remember the port");
    s.run(|_, _, _| act("Noted.", r#"{"type":"remember","note":"The port is 8080"}"#));
    s.say("/memory");
    assert!(s.posted("1. [codex] The port is 8080"));
    s.say("/new");
    s.say("@claude hi");
    let (_, job) = s.start().unwrap();
    assert!(job.prompt.contains("The port is 8080"), "notes stay");
    assert!(!job.prompt.contains("Noted."), "the chat before /new does not");
    s.say("/memory forget 1");
    assert!(s.posted("Deleted."));
}

#[test]
fn forwarded_text_is_never_a_command() {
    let mut s = Sim::new("");
    s.say("@codex hi");
    s.run(|_, _, _| "ok".into());
    let mut m = s.inbound("/mode council @all");
    m.forwarded = true;
    s.flow(|f| f.owner_message(&m, ""));
    s.run(|_, _, _| "ok".into());
    assert_eq!(s.turns.len(), 2, "one agent, as plain content");
    s.say("/status");
    assert!(s.posted("mode auto"));
}

#[test]
fn schedules_run_once_per_time_and_never_overlap() {
    let mut s = Sim::new("");
    s.say("/schedule add 0 8 * * * summarise the issues");
    assert!(s.posted("Name the agents"));
    s.say("/schedule add 0 25 * * * @codex x");
    assert!(s.posted("outside 0-23"));
    s.say("/schedule add 0 8 * * * @codex summarise\nthe  issues");
    assert!(s.posted("Schedule 1 added"));
    let conv = store::conversation_id(CHAT, None);
    let schedule = |s: &Sim| store::schedules(&s.c, None, Some(&conv)).unwrap().remove(0);
    assert_eq!(schedule(&s).prompt, "@codex summarise\nthe  issues");

    let first = schedule(&s).next_ms;
    s.flow(|f| f.tick(first - 1));
    assert_eq!(s.running(), 0, "too early");
    // Three days late: one run makes up for all that were missed.
    let late = first + 3 * 86_400_000;
    s.flow(|f| f.tick(late));
    s.flow(|f| f.tick(late));
    assert_eq!(s.running(), 1);
    let next = schedule(&s).next_ms;
    assert!(next > late);

    // Still running when the next time comes.
    s.flow(|f| f.tick(next));
    assert!(s.posted("Schedule 1 skipped") && s.running() == 1);
    s.run(|_, _, prompt| {
        assert!(prompt.contains("summarise"));
        "two open issues".into()
    });
    assert_eq!(s.turns, [("codex".to_string(), Kind::User)]);

    // Paused: nothing starts, and it is made up for afterwards.
    let next = schedule(&s).next_ms;
    s.say("/pause");
    s.flow(|f| f.tick(next));
    assert_eq!(s.running(), 0);
    s.say("/resume");
    s.flow(|f| f.tick(next));
    assert_eq!(s.running(), 1);

    s.say("/schedule remove 1");
    assert!(store::schedules(&s.c, None, None).unwrap().is_empty());
}

#[test]
fn old_tasks_are_deleted_but_running_ones_decisions_and_notes_stay() {
    let mut s = Sim::new("");
    s.say("/memory add uses SQLite");
    s.say("/debate @claude @codex which one?");
    s.run(|_, kind, _| match kind {
        Kind::VoteRequest => vote("approve", 1),
        Kind::CritiqueRequest => act("A", r#"{"type":"prefer","option":"A"}"#),
        _ => "my idea".into(),
    });
    s.say("@codex still busy");
    s.start().unwrap();
    let count = |s: &Sim, table: &str| -> i64 {
        s.c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)).unwrap()
    };
    assert_eq!(store::purge(&s.c, 0).unwrap(), 0);
    assert!(store::purge(&s.c, now_ms() + 1).unwrap() > 5);
    assert_eq!((count(&s, "tasks"), count(&s, "messages"), count(&s, "deliveries")), (1, 1, 1));
    assert_eq!((count(&s, "decisions"), count(&s, "memory")), (1, 1));
}

proptest::proptest! {
    #[test]
    fn names_are_found_in_any_text(text in "[@a-z_é😀. ]{0,40}") {
        for name in at_names(&text) {
            let written = format!("@{name}");
            proptest::prop_assert!(text.contains(&written));
        }
    }
}
