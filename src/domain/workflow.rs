//! The way of a job through its stages, as a pure function of the evidence.
//!
//! Nothing else moves a job forward. Agents can only add evidence, and the
//! owner can only decide gates; [`next`] then says what follows from both.

use super::{Completion, Gate, Mode, Outcome, Stage};

/// Result of a review of the current revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reviewed {
    Missing,
    Blocking,
    /// Passed, by another agent than the author or with the owner's consent.
    Passed,
    /// Passed, but the reviewer is the author's own agent and nobody agreed to
    /// that yet.
    WeakPass,
}

/// Result of the project's checks, or of the CI, for the current commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checked {
    Missing,
    Failed,
    Passed,
}

/// Everything that decides where a job goes. All of it belongs to the current
/// plan revision and the current commit; older evidence counts as missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    pub stage: Stage,
    pub mode: Mode,
    pub completion: Completion,
    /// The plan or research report that this round asked for is there.
    pub planned: bool,
    pub plan_review: Reviewed,
    pub plan_approved: bool,
    /// The work of this round is committed.
    pub committed: bool,
    pub code_review: Reviewed,
    pub checks: Checked,
    /// The quality audit of the current commit and its evidence. Only a
    /// supervised job needs one.
    pub audit: Reviewed,
    pub push_approved: bool,
    /// A pull request exists whose head is the current commit.
    pub pr_open: bool,
    pub ci: Checked,
    pub merge_approved: bool,
    /// The platform confirmed the merge.
    pub merged: bool,
    pub plan_rounds_left: bool,
    pub repairs_left: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// The work of this stage is not done yet.
    Wait,
    Enter(Stage),
    Ask(Gate),
    Finish(Outcome),
    /// Only the owner can help.
    Stop(Stopped),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    TooManyPlanRounds,
    TooManyRepairs,
}

pub fn next(f: &Facts) -> Next {
    let repair = if f.repairs_left { Next::Enter(Stage::Repair) } else { Next::Stop(Stopped::TooManyRepairs) };
    match f.stage {
        Stage::Plan if !f.planned => Next::Wait,
        Stage::Plan if f.mode == Mode::Quick => approved_plan(f),
        Stage::Plan => Next::Enter(Stage::PlanReview),
        Stage::PlanReview => match f.plan_review {
            Reviewed::Missing => Next::Wait,
            Reviewed::Blocking if f.plan_rounds_left => Next::Enter(Stage::Plan),
            Reviewed::Blocking => Next::Stop(Stopped::TooManyPlanRounds),
            Reviewed::WeakPass => Next::Ask(Gate::Review),
            Reviewed::Passed if f.mode == Mode::Research => Next::Enter(Stage::Report),
            Reviewed::Passed => approved_plan(f),
        },
        Stage::Implement | Stage::Repair if !f.committed => Next::Wait,
        Stage::Implement | Stage::Repair => Next::Enter(Stage::CodeReview),
        Stage::CodeReview => match f.code_review {
            Reviewed::Missing => Next::Wait,
            Reviewed::Blocking => repair,
            Reviewed::WeakPass => Next::Ask(Gate::Review),
            Reviewed::Passed => Next::Enter(Stage::Test),
        },
        Stage::Test => match f.checks {
            Checked::Missing => Next::Wait,
            Checked::Failed => repair,
            // Only a review of this very commit counts, also for the way back.
            Checked::Passed if f.code_review != Reviewed::Passed => Next::Enter(Stage::CodeReview),
            Checked::Passed if !quality_ok(f) => Next::Enter(Stage::QualityAudit),
            Checked::Passed => verified(f),
        },
        // An audit is about a reviewed and tested commit, or about nothing.
        Stage::QualityAudit if f.code_review != Reviewed::Passed => Next::Enter(Stage::CodeReview),
        Stage::QualityAudit if f.checks != Checked::Passed => Next::Enter(Stage::Test),
        Stage::QualityAudit if !audit_required(f.mode) => verified(f),
        Stage::QualityAudit => match f.audit {
            Reviewed::Missing => Next::Wait,
            Reviewed::Blocking => repair,
            // The owner may accept who audited, never what was found.
            Reviewed::WeakPass => Next::Ask(Gate::Review),
            Reviewed::Passed => verified(f),
        },
        Stage::Pr if !f.pr_open => Next::Wait,
        Stage::Pr => Next::Enter(Stage::Ci),
        Stage::Ci if !f.pr_open => Next::Enter(Stage::Test),
        Stage::Ci => match f.ci {
            Checked::Missing => Next::Wait,
            Checked::Failed => repair,
            // Both may have changed since the push, and GitHub knows of neither.
            Checked::Passed if f.code_review != Reviewed::Passed => Next::Enter(Stage::CodeReview),
            Checked::Passed if f.checks != Checked::Passed => Next::Enter(Stage::Test),
            Checked::Passed if !quality_ok(f) => Next::Enter(Stage::QualityAudit),
            Checked::Passed if f.completion != Completion::ManualMerge => Next::Enter(Stage::Report),
            Checked::Passed if !f.plan_approved => Next::Ask(Gate::Plan),
            Checked::Passed if !f.push_approved => Next::Enter(Stage::Test),
            Checked::Passed if !f.merge_approved => Next::Ask(Gate::Merge),
            Checked::Passed if go(f) => Next::Enter(Stage::Merge),
            Checked::Passed => Next::Wait,
        },
        Stage::Merge if f.merged => Next::Enter(Stage::Report),
        Stage::Merge => Next::Wait,
        Stage::Report => Next::Finish(match (f.mode, f.completion) {
            (Mode::Research, _) => Outcome::ResearchComplete,
            (_, Completion::LocalOnly) => Outcome::LocalComplete,
            (_, Completion::PrOnly) => Outcome::PrReady,
            (_, Completion::ManualMerge) => Outcome::Merged,
        }),
    }
}

fn approved_plan(f: &Facts) -> Next {
    if f.plan_approved { Next::Enter(Stage::Implement) } else { Next::Ask(Gate::Plan) }
}

/// Everything that has to hold for this commit before it leaves the computer
/// holds.
fn verified(f: &Facts) -> Next {
    if f.completion == Completion::LocalOnly {
        Next::Enter(Stage::Report)
    } else if !f.push_approved {
        Next::Ask(Gate::PushPr)
    } else {
        Next::Enter(Stage::Pr)
    }
}

/// Whether a job of this mode needs a quality audit of its commit.
pub fn audit_required(mode: Mode) -> bool {
    match mode {
        Mode::Supervised => true,
        Mode::Quick | Mode::Full | Mode::Council | Mode::Research => false,
    }
}

/// The audit is not needed, or it passed for the current commit.
pub fn quality_ok(f: &Facts) -> bool {
    !audit_required(f.mode) || f.audit == Reviewed::Passed
}

/// The merge gate. Everything has to hold for the same commit at once.
pub fn go(f: &Facts) -> bool {
    f.completion == Completion::ManualMerge
        && f.mode != Mode::Research
        && f.plan_approved
        && f.committed
        && f.code_review == Reviewed::Passed
        && f.checks == Checked::Passed
        && quality_ok(f)
        && f.push_approved
        && f.pr_open
        && f.ci == Checked::Passed
        && f.merge_approved
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::{Just, Strategy, any, prop_oneof};
    use proptest::{prop_assert, proptest};

    fn facts() -> Facts {
        Facts {
            stage: Stage::Plan,
            mode: Mode::Full,
            completion: Completion::ManualMerge,
            planned: false,
            plan_review: Reviewed::Missing,
            plan_approved: false,
            committed: false,
            code_review: Reviewed::Missing,
            checks: Checked::Missing,
            audit: Reviewed::Missing,
            push_approved: false,
            pr_open: false,
            ci: Checked::Missing,
            merge_approved: false,
            merged: false,
            plan_rounds_left: true,
            repairs_left: true,
        }
    }

    /// Follow the stages as long as no new evidence is needed.
    fn walk(f: &mut Facts) -> Next {
        for _ in 0..20 {
            match next(f) {
                Next::Enter(stage) => f.stage = stage,
                other => return other,
            }
        }
        panic!("goes round in circles: {f:?}");
    }

    #[test]
    fn the_full_way_stops_at_every_gate() {
        let mut f = facts();
        assert_eq!(walk(&mut f), Next::Wait);
        f.planned = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::PlanReview));
        f.plan_review = Reviewed::Passed;
        assert_eq!(walk(&mut f), Next::Ask(Gate::Plan));
        f.plan_approved = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::Implement));
        f.committed = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::CodeReview));
        f.code_review = Reviewed::Passed;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::Test));
        f.checks = Checked::Passed;
        assert_eq!(walk(&mut f), Next::Ask(Gate::PushPr));
        f.push_approved = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::Pr));
        f.pr_open = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::Ci));
        f.ci = Checked::Passed;
        assert_eq!(walk(&mut f), Next::Ask(Gate::Merge));
        f.merge_approved = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::Merge));
        f.merged = true;
        assert_eq!(walk(&mut f), Next::Finish(Outcome::Merged));
    }

    #[test]
    fn with_green_ci_nobody_waits_for_what_will_not_come() {
        let all = Facts {
            stage: Stage::Ci,
            planned: true,
            plan_review: Reviewed::Passed,
            plan_approved: true,
            committed: true,
            code_review: Reviewed::Passed,
            checks: Checked::Passed,
            push_approved: true,
            pr_open: true,
            ci: Checked::Passed,
            merge_approved: true,
            ..facts()
        };
        assert_eq!(next(&all), Next::Enter(Stage::Merge));
        for (missing, expected) in [
            (Facts { code_review: Reviewed::Blocking, ..all }, Next::Enter(Stage::CodeReview)),
            (Facts { checks: Checked::Missing, ..all }, Next::Enter(Stage::Test)),
            (Facts { plan_approved: false, ..all }, Next::Ask(Gate::Plan)),
            (Facts { push_approved: false, ..all }, Next::Enter(Stage::Test)),
            (Facts { pr_open: false, ..all }, Next::Enter(Stage::Test)),
            (Facts { merge_approved: false, ..all }, Next::Ask(Gate::Merge)),
        ] {
            assert_eq!(next(&missing), expected, "{missing:?}");
        }
    }

    #[test]
    fn trouble_leads_to_a_repair_or_to_the_owner() {
        for (stage, set) in [
            (Stage::CodeReview, (|f| f.code_review = Reviewed::Blocking) as fn(&mut Facts)),
            (Stage::Test, |f| f.checks = Checked::Failed),
            (Stage::Ci, |f| f.ci = Checked::Failed),
        ] {
            let mut f = Facts { stage, code_review: Reviewed::Passed, pr_open: true, ..facts() };
            set(&mut f);
            assert_eq!(next(&f), Next::Enter(Stage::Repair));
            f.repairs_left = false;
            assert_eq!(next(&f), Next::Stop(Stopped::TooManyRepairs));
        }
        let mut f = Facts { stage: Stage::PlanReview, plan_review: Reviewed::Blocking, ..facts() };
        assert_eq!(next(&f), Next::Enter(Stage::Plan));
        f.plan_rounds_left = false;
        assert_eq!(next(&f), Next::Stop(Stopped::TooManyPlanRounds));
    }

    #[test]
    fn other_modes_and_completions_end_earlier() {
        let mut f = Facts { mode: Mode::Quick, planned: true, ..facts() };
        assert_eq!(walk(&mut f), Next::Ask(Gate::Plan), "a small job skips only the plan review");
        let mut f = Facts { mode: Mode::Research, planned: true, plan_review: Reviewed::Passed, ..facts() };
        assert_eq!(walk(&mut f), Next::Finish(Outcome::ResearchComplete));
        let done = Facts { stage: Stage::Test, code_review: Reviewed::Passed, checks: Checked::Passed, ..facts() };
        let mut f = Facts { completion: Completion::LocalOnly, ..done };
        assert_eq!(walk(&mut f), Next::Finish(Outcome::LocalComplete));
        let mut f =
            Facts { completion: Completion::PrOnly, push_approved: true, pr_open: true, ci: Checked::Passed, ..done };
        assert_eq!(walk(&mut f), Next::Finish(Outcome::PrReady));
    }

    #[test]
    fn a_supervised_job_is_audited_before_anything_follows() {
        let mut f = Facts { mode: Mode::Supervised, ..facts() };
        f.planned = true;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::PlanReview), "the plan is reviewed as in full");
        f.plan_review = Reviewed::Passed;
        f.plan_approved = true;
        f.committed = true;
        f.code_review = Reviewed::Passed;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::Test));
        f.checks = Checked::Passed;
        assert_eq!((walk(&mut f), f.stage), (Next::Wait, Stage::QualityAudit));
        f.audit = Reviewed::WeakPass;
        assert_eq!(walk(&mut f), Next::Ask(Gate::Review));
        f.audit = Reviewed::Blocking;
        assert_eq!(next(&f), Next::Enter(Stage::Repair));
        f.repairs_left = false;
        assert_eq!(next(&f), Next::Stop(Stopped::TooManyRepairs), "nobody can accept a blocking audit");
        f.audit = Reviewed::Passed;
        assert_eq!(walk(&mut f), Next::Ask(Gate::PushPr));
        f.push_approved = true;
        f.pr_open = true;
        f.ci = Checked::Passed;
        f.merge_approved = true;
        f.stage = Stage::Ci;
        assert_eq!(next(&f), Next::Enter(Stage::Merge));
        for (stale, expected) in [
            (Facts { audit: Reviewed::Missing, ..f }, Next::Enter(Stage::QualityAudit)),
            (Facts { audit: Reviewed::WeakPass, ..f }, Next::Enter(Stage::QualityAudit)),
        ] {
            assert_eq!(next(&stale), expected, "{stale:?}");
            assert!(!go(&stale));
        }
        for completion in [Completion::LocalOnly, Completion::PrOnly] {
            let done = Facts { stage: Stage::QualityAudit, completion, ..f };
            assert_eq!(next(&Facts { audit: Reviewed::Missing, ..done }), Next::Wait, "{completion}");
        }
        let local = Facts { stage: Stage::Test, completion: Completion::LocalOnly, ..f };
        assert_eq!(next(&Facts { audit: Reviewed::Missing, ..local }), Next::Enter(Stage::QualityAudit));
        assert_eq!(next(&Facts { stage: Stage::QualityAudit, ..local }), Next::Enter(Stage::Report));
    }

    #[test]
    fn other_modes_need_no_audit() {
        for mode in [Mode::Quick, Mode::Full, Mode::Council] {
            let f = Facts {
                stage: Stage::Test,
                mode,
                completion: Completion::LocalOnly,
                code_review: Reviewed::Passed,
                checks: Checked::Passed,
                ..facts()
            };
            assert_eq!(next(&f), Next::Enter(Stage::Report), "{mode}");
            assert_eq!(next(&Facts { stage: Stage::QualityAudit, ..f }), Next::Enter(Stage::Report));
        }
    }

    fn any_facts() -> impl Strategy<Value = Facts> {
        let reviewed = || {
            prop_oneof![
                Just(Reviewed::Missing),
                Just(Reviewed::Blocking),
                Just(Reviewed::Passed),
                Just(Reviewed::WeakPass)
            ]
        };
        let checked = || prop_oneof![Just(Checked::Missing), Just(Checked::Failed), Just(Checked::Passed)];
        let places = (
            proptest::sample::select(Stage::ALL),
            proptest::sample::select(Mode::ALL),
            proptest::sample::select(Completion::ALL),
        );
        (places, (reviewed(), reviewed(), reviewed()), checked(), checked(), any::<[bool; 9]>()).prop_map(
            |((stage, mode, completion), (plan_review, code_review, audit), checks, ci, b)| Facts {
                stage,
                mode,
                completion,
                planned: b[0],
                plan_review,
                plan_approved: b[1],
                committed: b[2],
                code_review,
                checks,
                audit,
                push_approved: b[3],
                pr_open: b[4],
                ci,
                merge_approved: b[5],
                merged: b[6],
                plan_rounds_left: b[7],
                repairs_left: b[8],
            },
        )
    }

    proptest! {
        #[test]
        fn no_evidence_is_ever_skipped(f in any_facts()) {
            match next(&f) {
                Next::Enter(Stage::Implement) => prop_assert!(f.plan_approved && f.mode != Mode::Research),
                // From CI it goes back, to look at everything again.
                Next::Enter(Stage::Test) if f.stage != Stage::Ci => prop_assert!(f.code_review == Reviewed::Passed),
                Next::Enter(Stage::Pr) => prop_assert!(
                    f.push_approved && f.checks == Checked::Passed && f.code_review == Reviewed::Passed
                        && quality_ok(&f) && f.completion != Completion::LocalOnly
                ),
                Next::Enter(Stage::Merge) => prop_assert!(go(&f)),
                Next::Enter(Stage::Report) if f.stage == Stage::Merge => prop_assert!(f.merged),
                Next::Enter(Stage::Report) if f.stage == Stage::Ci => prop_assert!(
                    f.ci == Checked::Passed && f.checks == Checked::Passed && f.code_review == Reviewed::Passed
                        && quality_ok(&f)
                ),
                // Whatever the completion: a supervised job never ends untested
                // or unaudited.
                Next::Enter(Stage::Report) if matches!(f.stage, Stage::Test | Stage::QualityAudit) => prop_assert!(
                    f.checks == Checked::Passed && f.code_review == Reviewed::Passed && quality_ok(&f)
                ),
                Next::Ask(Gate::PushPr) => prop_assert!(
                    f.checks == Checked::Passed && f.code_review == Reviewed::Passed && quality_ok(&f)
                ),
                Next::Ask(Gate::Merge) => prop_assert!(
                    f.ci == Checked::Passed && f.completion == Completion::ManualMerge && quality_ok(&f)
                ),
                // The owner is asked about who audited, never about what was found.
                Next::Ask(Gate::Review) if f.stage == Stage::QualityAudit => prop_assert!(
                    f.audit == Reviewed::WeakPass && audit_required(f.mode)
                ),
                _ => {}
            }
        }

        #[test]
        fn waiting_for_github_means_that_github_can_end_it(f in any_facts()) {
            if f.stage == Stage::Ci && f.committed && next(&f) == Next::Wait {
                prop_assert!(f.pr_open && f.ci == Checked::Missing);
            }
        }

        #[test]
        fn fixed_evidence_never_loops(f in any_facts()) {
            // Entering Plan or Repair asks for new evidence, so a walk ends there.
            let mut f = f;
            for _ in 0..12 {
                match next(&f) {
                    Next::Enter(Stage::Plan | Stage::Repair) => return Ok(()),
                    Next::Enter(stage) => f.stage = stage,
                    _ => return Ok(()),
                }
            }
            prop_assert!(false, "{f:?}");
        }
    }
}
