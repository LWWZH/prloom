//! Tracking engine: episode/round accounting, dispatch gates, the
//! post-push settlement gate and review carry-over handling.
//!
//! Everything here is a pure state transition over
//! `(TrackerState, PullRequestSnapshot, Evaluation, now)` so the whole
//! spec §7–§9 surface can be tested without GitHub or OpenCode.

use crate::domain::*;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Normal tracking, no settlement in progress.
    Active,
    /// A worker pushed; waiting for checks terminal + mergeable known.
    Settling,
    /// Old Request-Changes carried over to a new head; episode continues.
    WaitingReReview,
    /// Settled clean: episode ended, waiting for merge.
    WaitingMerge,
    /// Auto budget exhausted; manual extras still possible.
    Exhausted,
    Merged,
    Closed,
}

impl Phase {
    pub fn label(&self) -> &'static str {
        match self {
            Phase::Active => "Active",
            Phase::Settling => "Settling",
            Phase::WaitingReReview => "Waiting ReReview",
            Phase::WaitingMerge => "Waiting Merge",
            Phase::Exhausted => "Exhausted",
            Phase::Merged => "Merged",
            Phase::Closed => "Closed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchSource {
    Auto,
    Manual,
}

impl DispatchSource {
    pub fn label(&self) -> &'static str {
        match self {
            DispatchSource::Auto => "auto",
            DispatchSource::Manual => "manual",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackerState {
    pub number: u64,
    pub episode: u64,
    pub auto_rounds_used: u32,
    pub manual_extra_rounds: u32,
    pub last_signature: Option<String>,
    /// True when the last dispatch on `last_signature` ended without the
    /// remote moving (no-change / crash / cancel / push-reject): the same
    /// signature must never auto-redispatch (spec §9.5).
    pub suppress_signature: bool,
    pub last_dispatch_sha: Option<String>,
    pub last_dispatch_reasons: Vec<String>,
    pub last_stop_reason: Option<String>,
    pub settling_started_at: Option<DateTime<Utc>>,
    pub settling_new_sha: Option<String>,
    pub phase: Phase,
    pub episode_ended: bool,
}

impl TrackerState {
    pub fn new(number: u64) -> Self {
        Self {
            number,
            episode: 1,
            auto_rounds_used: 0,
            manual_extra_rounds: 0,
            last_signature: None,
            suppress_signature: false,
            last_dispatch_sha: None,
            last_dispatch_reasons: vec![],
            last_stop_reason: None,
            settling_started_at: None,
            settling_new_sha: None,
            phase: Phase::Active,
            episode_ended: false,
        }
    }

    pub fn is_settling(&self) -> bool {
        self.phase == Phase::Settling
    }

    pub fn settling_timed_out(&self, now: DateTime<Utc>, timeout_minutes: u64) -> bool {
        match (self.phase == Phase::Settling, self.settling_started_at) {
            (true, Some(start)) => {
                now.signed_duration_since(start).num_minutes() >= timeout_minutes as i64
            }
            _ => false,
        }
    }

    fn start_new_episode(&mut self) {
        self.episode += 1;
        self.auto_rounds_used = 0;
        self.manual_extra_rounds = 0;
        self.suppress_signature = false;
        self.last_signature = None;
        self.episode_ended = false;
        self.phase = Phase::Active;
        self.last_stop_reason = None;
    }

    fn end_episode(&mut self) {
        self.episode_ended = true;
        self.phase = Phase::WaitingMerge;
        self.last_stop_reason = Some("waiting merge: episode complete".into());
    }

    /// Explicit user reset of the current episode's round budget (#15):
    /// fresh auto/manual counters and cleared same-signature suppression,
    /// so Auto may retry the same head SHA + reasons — subject to every
    /// `decide()` gate again. The episode number, dispatch history and
    /// settlement state are kept; only `Phase::Exhausted` returns to
    /// `Phase::Active` (all other phases untouched, `Settling` included),
    /// and only its stale budget-exhausted stop reason is cleared with it
    /// — other stop reasons (e.g. "pushed; settling") are kept.
    pub fn reset_rounds(&mut self) {
        self.auto_rounds_used = 0;
        self.manual_extra_rounds = 0;
        self.suppress_signature = false;
        self.last_signature = None;
        if self.phase == Phase::Exhausted {
            self.phase = Phase::Active;
            self.last_stop_reason = None;
        }
    }

    /// Record that the selected worker backend actually started (spec §9.4):
    /// only now does a round count. The first manual dispatch of an episode
    /// consumes auto budget; manual dispatches beyond the budget are counted separately
    /// and never restore it.
    pub fn record_round_started(
        &mut self,
        source: DispatchSource,
        signature: String,
        sha: &str,
        reasons: &[ActionableReason],
        auto_limit: u32,
    ) {
        self.last_signature = Some(signature);
        self.last_dispatch_sha = Some(sha.to_string());
        self.last_dispatch_reasons = reasons.iter().map(|r| r.key()).collect();
        self.suppress_signature = false;
        self.last_stop_reason = None;
        match source {
            DispatchSource::Auto => self.auto_rounds_used += 1,
            DispatchSource::Manual => {
                if self.auto_rounds_used < auto_limit {
                    self.auto_rounds_used += 1;
                } else {
                    self.manual_extra_rounds += 1;
                }
            }
        }
    }
}

/// Outcome of a finished worker, judged by actual remote state (spec §10.8),
/// not by the selected backend's exit code alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerOutcome {
    /// Remote head moved since dispatch -> enter settlement.
    PushedNewSha { remote_sha: String },
    /// Worker exited without any remote change.
    NoChanges,
    /// Worker exited non-zero / crashed without pushing.
    CrashedNoPush,
    /// Cancelled before anything reached the remote.
    CancelledNoPush,
    /// Cancelled after the change had already reached the remote.
    CancelledAfterPush { remote_sha: String },
    /// Push refused (typically because the remote moved externally).
    PushRejected { remote_sha: Option<String> },
    /// Infrastructure failure before the selected backend started; never counted.
    InfraFailed { message: String },
}

impl WorkerOutcome {
    pub fn stop_reason(&self) -> String {
        match self {
            WorkerOutcome::PushedNewSha { .. } => "pushed; settling".into(),
            WorkerOutcome::NoChanges => {
                "no changes pushed; same-signature auto redispatch suppressed".into()
            }
            WorkerOutcome::CrashedNoPush => {
                "worker crashed without pushing; same-signature suppressed".into()
            }
            WorkerOutcome::CancelledNoPush => {
                "cancelled before push; same-signature suppressed".into()
            }
            WorkerOutcome::CancelledAfterPush { .. } => "cancelled after push; settling".into(),
            WorkerOutcome::PushRejected { .. } => {
                "push rejected; will re-evaluate latest remote head".into()
            }
            WorkerOutcome::InfraFailed { message } => {
                format!("infrastructure failure (not counted): {message}")
            }
        }
    }
}

pub fn record_outcome(tracker: &mut TrackerState, outcome: &WorkerOutcome, now: DateTime<Utc>) {
    tracker.last_stop_reason = Some(outcome.stop_reason());
    match outcome {
        WorkerOutcome::PushedNewSha { remote_sha }
        | WorkerOutcome::CancelledAfterPush { remote_sha } => {
            tracker.phase = Phase::Settling;
            tracker.settling_started_at = Some(now);
            tracker.settling_new_sha = Some(remote_sha.clone());
            tracker.suppress_signature = false;
        }
        WorkerOutcome::NoChanges
        | WorkerOutcome::CrashedNoPush
        | WorkerOutcome::CancelledNoPush
        | WorkerOutcome::PushRejected { .. } => {
            tracker.suppress_signature = true;
            if tracker.phase == Phase::Settling {
                tracker.phase = Phase::Active;
            }
        }
        WorkerOutcome::InfraFailed { .. } => {
            // Not counted, not suppressed: next successful poll may retry.
            tracker.suppress_signature = false;
        }
    }
}

/// The settlement gate (spec §8.2): every check on the new head terminal
/// AND mergeable no longer UNKNOWN. Nothing bypasses this gate.
/// "Terminal" includes unusual-terminal/unknown checks: opening the
/// gate only allows re-evaluation (a genuine failure elsewhere may
/// dispatch); it does not settle clean — clean additionally requires
/// every check passing (see `decide`).
pub fn settlement_gate_open(pr: &PullRequestSnapshot) -> bool {
    pr.all_current_checks_terminal() && pr.mergeable != Mergeable::Unknown
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Dispatch,
    Wait(String),
}

#[allow(dead_code)] // `now` is carried for callers/logging symmetry with timeout checks.
pub struct DecideCtx {
    pub me: String,
    /// True only when the snapshot comes from a fresh, successful fetch
    /// for this PR (spec §7/§14). Stale state never dispatches.
    pub fresh: bool,
    pub has_active_worker: bool,
    pub auto_limit: u32,
    /// Global auto-resolve switch. When false, Auto decisions wait;
    /// Manual decisions are unaffected. Bookkeeping that runs before
    /// the Auto branch (settlement, episode end/start, carry-over)
    /// still happens either way.
    pub auto_resolve_enabled: bool,
    /// Whether this PR matches at least one kind in the persisted
    /// auto-resolve scope (#43), precomputed by the caller via the
    /// Dashboard `filter_matches` predicates so the engine stays
    /// pure and single-sourced. Only consulted in the Auto branch
    /// after the master switch; Manual ignores it entirely.
    pub auto_resolve_eligible: bool,
    /// Human-readable scope (e.g. `"CI Failed"`, `"none"`) for the
    /// category stop reason; empty when the caller has no scope to
    /// name (the Manual path passes `true` with the configured label;
    /// the Manual branch ignores both fields).
    pub auto_resolve_scope_label: String,
    pub now: DateTime<Utc>,
}

/// The single dispatch gate. Mutates episode/phase bookkeeping
/// (settlement completion, episode end/start, exhaustion) as a side
/// effect of evaluation, then answers dispatch-or-wait for `source`.
pub fn decide(
    tracker: &mut TrackerState,
    pr: &PullRequestSnapshot,
    ev: &Evaluation,
    ctx: &DecideCtx,
    source: DispatchSource,
) -> Decision {
    // Terminal PR states stop everything immediately (spec §7.1).
    match pr.state {
        PrState::Merged => {
            tracker.phase = Phase::Merged;
            tracker.episode_ended = true;
            return Decision::Wait("merged".into());
        }
        PrState::Closed => {
            tracker.phase = Phase::Closed;
            tracker.episode_ended = true;
            return Decision::Wait("closed".into());
        }
        PrState::Open => {}
    }

    // Post-push settlement gate: absolute, for auto and manual alike.
    if tracker.is_settling() {
        if settlement_gate_open(pr) {
            tracker.settling_started_at = None;
            tracker.settling_new_sha = None;
            tracker.phase = Phase::Active;
        } else {
            return Decision::Wait(
                "settling: waiting for checks terminal and mergeable != UNKNOWN".into(),
            );
        }
    }

    if !ev.is_actionable() {
        // Clean settle requires every current check *passing*, not
        // merely terminal: an unusual-terminal-only PR (cancelled /
        // stale / action-required / unknown conclusion) must not end
        // its episode as Waiting Merge. An empty rollup is vacuously
        // passing (nothing blocking).
        let settled_clean = pr.all_current_checks_passing()
            && pr.mergeable == Mergeable::Mergeable
            && !ev.carry_over;
        if settled_clean {
            if !tracker.episode_ended {
                tracker.end_episode();
            }
            return Decision::Wait("waiting merge".into());
        }
        if ev.carry_over {
            // Waiting ReReview does NOT end the episode or reset budget.
            tracker.phase = Phase::WaitingReReview;
            return Decision::Wait("waiting re-review (carry-over)".into());
        }
        if tracker.phase == Phase::WaitingMerge {
            tracker.phase = Phase::Active;
        }
        // Name the unusual state only when nothing is pending —
        // mirrors the UI's pending-first precedence (`Waiting CI`).
        if !pr.has_pending_current_checks()
            && let Some(c) = pr.dominant_unusual_check()
        {
            return Decision::Wait(format!("unusual CI state: {}", c.state_word()));
        }
        return Decision::Wait("no actionable reasons".into());
    }

    // Actionable from here on.
    if tracker.episode_ended {
        tracker.start_new_episode();
    }
    if tracker.phase == Phase::WaitingReReview || tracker.phase == Phase::WaitingMerge {
        tracker.phase = Phase::Active;
    }

    // Hard gates shared by auto and manual (spec §7 conditions 1–8).
    if pr.author != ctx.me {
        return Decision::Wait("not authored by @me".into());
    }
    if !pr.details_ok {
        return Decision::Wait("per-PR details unavailable".into());
    }
    if !ctx.fresh {
        return Decision::Wait("stale GitHub state".into());
    }
    if !pr.head_can_push || pr.head_owner.is_none() || pr.head_repo.is_none() {
        tracker.last_stop_reason = Some("head repository is not writable".into());
        return Decision::Wait("head repository is not writable".into());
    }
    if ctx.has_active_worker {
        return Decision::Wait("a worker is already active for this PR".into());
    }

    if source == DispatchSource::Auto {
        if !ctx.auto_resolve_enabled {
            tracker.last_stop_reason =
                Some("auto resolve disabled (toggle with A or in Settings)".into());
            return Decision::Wait("auto resolve disabled".into());
        }
        if !ctx.auto_resolve_eligible {
            // Category scope (#43): same bookkeeping/progress rules as
            // AUTO-OFF above (settlement/episode/carry-over already ran;
            // budgets/dedup untouched), just a narrower decline. The
            // master switch takes precedence so its reason stays the
            // primary explanation when both apply.
            let scope = if ctx.auto_resolve_scope_label.is_empty() {
                "none".to_string()
            } else {
                ctx.auto_resolve_scope_label.clone()
            };
            tracker.last_stop_reason = Some(format!(
                "auto-resolve disabled for this category — scope: {scope}"
            ));
            return Decision::Wait("auto-resolve not enabled for this category".into());
        }
        if tracker.auto_rounds_used >= ctx.auto_limit {
            tracker.phase = Phase::Exhausted;
            tracker.last_stop_reason = Some(format!(
                "auto round budget exhausted ({}/{})",
                tracker.auto_rounds_used, ctx.auto_limit
            ));
            return Decision::Wait("auto round budget exhausted".into());
        }
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        if tracker.suppress_signature && tracker.last_signature.as_deref() == Some(sig.as_str()) {
            return Decision::Wait("duplicate dispatch signature suppressed".into());
        }
    }
    Decision::Dispatch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::test_support::*;

    fn ctx(now: DateTime<Utc>) -> DecideCtx {
        DecideCtx {
            me: "me".into(),
            fresh: true,
            has_active_worker: false,
            auto_limit: 3,
            auto_resolve_enabled: true,
            auto_resolve_eligible: true,
            auto_resolve_scope_label: "Needs Attention (all actionable)".into(),
            now,
        }
    }

    fn ctx_ineligible(now: DateTime<Utc>) -> DecideCtx {
        DecideCtx {
            auto_resolve_eligible: false,
            auto_resolve_scope_label: "CI Failed".into(),
            ..ctx(now)
        }
    }

    fn ctx_auto_off(now: DateTime<Utc>) -> DecideCtx {
        DecideCtx {
            auto_resolve_enabled: false,
            ..ctx(now)
        }
    }

    fn failing_pr() -> PullRequestSnapshot {
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        pr
    }

    #[test]
    fn first_manual_consumes_auto_budget() {
        let mut t = TrackerState::new(42);
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Manual, sig, &pr.head_sha, &ev.reasons, 3);
        assert_eq!(t.auto_rounds_used, 1);
        assert_eq!(t.manual_extra_rounds, 0);
    }

    #[test]
    fn manual_beyond_budget_counts_separately_and_never_restores() {
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 3;
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Manual, sig, &pr.head_sha, &ev.reasons, 3);
        assert_eq!(t.auto_rounds_used, 3);
        assert_eq!(t.manual_extra_rounds, 1);
    }

    #[test]
    fn third_auto_round_then_exhausted() {
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        for i in 1..=3 {
            assert_eq!(
                decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
                Decision::Dispatch,
                "round {i}"
            );
            let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
            t.record_round_started(DispatchSource::Auto, sig, &pr.head_sha, &ev.reasons, 3);
            t.suppress_signature = false;
        }
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::Exhausted);
        // Manual still allowed through every other gate.
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Manual),
            Decision::Dispatch
        );
    }

    #[test]
    fn settling_blocks_until_gate_opens() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        let mut pr = failing_pr();
        pr.head_sha = "bbb222".into();
        pr.checks[0].head_sha = "bbb222".into();
        t.phase = Phase::Settling;
        t.settling_started_at = Some(now);
        // Checks still pending on new head.
        pr.checks[0].status = CheckStatus::InProgress;
        pr.checks[0].conclusion = Conclusion::Unknown;
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        // Mergeable UNKNOWN also blocks even with terminal checks.
        pr.checks[0].status = CheckStatus::Completed;
        pr.checks[0].conclusion = Conclusion::Failure;
        pr.mergeable = Mergeable::Unknown;
        let ev = evaluate(&pr, "me");
        assert!(ev.is_actionable());
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Manual),
            Decision::Wait(_)
        ));
        // Gate opens -> actionable again.
        pr.mergeable = Mergeable::Mergeable;
        let ev = evaluate(&pr, "me");
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        assert!(!t.is_settling());
    }

    #[test]
    fn settling_timeout_only_warns_never_dispatches() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.phase = Phase::Settling;
        t.settling_started_at = Some(now - chrono::Duration::minutes(45));
        assert!(t.settling_timed_out(now, 30));
        let mut pr = failing_pr();
        pr.checks[0].status = CheckStatus::InProgress;
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
    }

    fn pr_with_check(status: CheckStatus, conclusion: Conclusion) -> PullRequestSnapshot {
        let mut pr = base_pr();
        pr.checks.push(check("ci", "aaa111", status, conclusion));
        pr
    }

    #[test]
    fn unusual_only_pr_never_settles_clean_or_dispatches() {
        let now = Utc::now();
        for conclusion in [
            Conclusion::ActionRequired,
            Conclusion::Cancelled,
            Conclusion::Stale,
            Conclusion::Unknown,
        ] {
            let pr = pr_with_check(CheckStatus::Completed, conclusion);
            assert_eq!(pr.mergeable, Mergeable::Mergeable);
            let ev = evaluate(&pr, "me");
            assert!(!ev.is_actionable(), "{conclusion:?}");
            for source in [DispatchSource::Auto, DispatchSource::Manual] {
                let mut t = TrackerState::new(42);
                match decide(&mut t, &pr, &ev, &ctx(now), source) {
                    Decision::Wait(why) => assert!(
                        why.contains("unusual CI state"),
                        "{conclusion:?}/{source:?}: {why}"
                    ),
                    Decision::Dispatch => panic!("{conclusion:?} must never dispatch"),
                }
                assert_eq!(t.phase, Phase::Active, "{conclusion:?}");
                assert!(!t.episode_ended, "{conclusion:?}");
                assert_eq!(t.auto_rounds_used, 0, "{conclusion:?}");
            }
        }
        // Unknown *status* (future GitHub value) behaves the same.
        let pr = pr_with_check(CheckStatus::Unknown, Conclusion::Unknown);
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::Active);
        assert!(!t.episode_ended);
    }

    #[test]
    fn pending_plus_unusual_wait_reason_names_pending_not_unusual() {
        // Pending-first precedence, mirroring the UI label: with a
        // pending check present the wait reason must not name the
        // unusual check.
        let now = Utc::now();
        let mut pr = base_pr();
        pr.checks.push(check(
            "gate",
            "aaa111",
            CheckStatus::Waiting,
            Conclusion::Unknown,
        ));
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Cancelled,
        ));
        let ev = evaluate(&pr, "me");
        assert!(!ev.is_actionable());
        for source in [DispatchSource::Auto, DispatchSource::Manual] {
            let mut t = TrackerState::new(42);
            match decide(&mut t, &pr, &ev, &ctx(now), source) {
                Decision::Wait(why) => {
                    assert_eq!(why, "no actionable reasons", "{source:?}: {why}")
                }
                Decision::Dispatch => panic!("pending+unusual must never dispatch"),
            }
            assert_eq!(t.phase, Phase::Active);
            assert!(!t.episode_ended);
        }
    }

    #[test]
    fn unusual_does_not_block_settlement_gate_for_genuine_failure() {
        let now = Utc::now();
        // Settling: unusual-terminal checks open the gate (settlement
        // bookkeeping completes) but do NOT end the episode clean.
        let mut t = TrackerState::new(42);
        t.phase = Phase::Settling;
        t.settling_started_at = Some(now);
        t.settling_new_sha = Some("aaa111".into());
        let pr = pr_with_check(CheckStatus::Completed, Conclusion::Cancelled);
        let ev = evaluate(&pr, "me");
        assert!(settlement_gate_open(&pr));
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert!(!t.is_settling());
        assert_eq!(t.phase, Phase::Active);
        assert!(!t.episode_ended);
        // Failure + unusual alongside: still dispatches on the failure.
        let mut pr2 = base_pr();
        pr2.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        pr2.checks.push(check(
            "deploy",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::ActionRequired,
        ));
        let ev2 = evaluate(&pr2, "me");
        assert!(ev2.is_actionable());
        let mut t2 = TrackerState::new(42);
        assert_eq!(
            decide(&mut t2, &pr2, &ev2, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        assert_eq!(
            decide(&mut t2, &pr2, &ev2, &ctx(now), DispatchSource::Manual),
            Decision::Dispatch
        );
    }

    #[test]
    fn pending_statuses_still_block_settlement_gate() {
        let now = Utc::now();
        for status in [
            CheckStatus::Queued,
            CheckStatus::InProgress,
            CheckStatus::Requested,
            CheckStatus::Waiting,
            CheckStatus::Pending,
            CheckStatus::Expected,
        ] {
            let mut t = TrackerState::new(42);
            t.phase = Phase::Settling;
            t.settling_started_at = Some(now);
            let pr = pr_with_check(status, Conclusion::Unknown);
            assert!(!settlement_gate_open(&pr), "{status:?}");
            let ev = evaluate(&pr, "me");
            assert!(matches!(
                decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
                Decision::Wait(_)
            ));
            assert!(t.is_settling(), "{status:?} must stay settling");
        }
    }

    #[test]
    fn skipped_and_neutral_only_pr_settles_clean() {
        let now = Utc::now();
        for conclusion in [
            Conclusion::Skipped,
            Conclusion::Neutral,
            Conclusion::Success,
        ] {
            let pr = pr_with_check(CheckStatus::Completed, conclusion);
            let ev = evaluate(&pr, "me");
            let mut t = TrackerState::new(42);
            assert!(matches!(
                decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
                Decision::Wait(_)
            ));
            assert_eq!(t.phase, Phase::WaitingMerge, "{conclusion:?}");
            assert!(t.episode_ended, "{conclusion:?}");
        }
        // Mixed success + skipped is still clean.
        let mut pr = base_pr();
        pr.checks.push(check(
            "a",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Success,
        ));
        pr.checks.push(check(
            "b",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Skipped,
        ));
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::WaitingMerge);
    }

    #[test]
    fn unusual_only_pr_unends_waiting_merge_episode() {
        // A tracker persisted as WaitingMerge by the old buggy
        // classification self-heals on the next decide(): phase resets
        // to Active and the episode is not treated as ended-clean.
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.phase = Phase::WaitingMerge;
        t.episode_ended = true;
        let pr = pr_with_check(CheckStatus::Completed, Conclusion::Stale);
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::Active);
    }

    #[test]
    fn carry_over_waits_rereview_and_keeps_episode() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 1;
        let mut pr = base_pr();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "old999"));
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::WaitingReReview);
        assert_eq!(t.episode, 1);
        assert_eq!(t.auto_rounds_used, 1);
        assert!(!t.episode_ended);
    }

    #[test]
    fn new_review_on_new_head_reuses_episode_budget() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 1;
        t.phase = Phase::WaitingReReview;
        let mut pr = base_pr();
        pr.head_sha = "bbb222".into();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "bbb222"));
        let ev = evaluate(&pr, "me");
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        assert_eq!(t.episode, 1);
        assert_eq!(t.auto_rounds_used, 1);
    }

    #[test]
    fn waiting_merge_ends_episode_then_new_problem_starts_fresh() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 3;
        let pr = base_pr(); // clean, mergeable, no checks
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::WaitingMerge);
        assert!(t.episode_ended);
        // New external problem -> new episode, budget reset.
        let pr2 = failing_pr();
        let ev2 = evaluate(&pr2, "me");
        assert_eq!(
            decide(&mut t, &pr2, &ev2, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        assert_eq!(t.episode, 2);
        assert_eq!(t.auto_rounds_used, 0);
    }

    #[test]
    fn no_change_suppresses_same_signature_but_manual_allowed() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Auto, sig, &pr.head_sha, &ev.reasons, 3);
        record_outcome(&mut t, &WorkerOutcome::NoChanges, now);
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Manual),
            Decision::Dispatch
        );
    }

    #[test]
    fn new_sha_after_push_uses_new_signature() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Auto, sig, &pr.head_sha, &ev.reasons, 3);
        record_outcome(
            &mut t,
            &WorkerOutcome::PushedNewSha {
                remote_sha: "ccc333".into(),
            },
            now,
        );
        assert_eq!(t.phase, Phase::Settling);
        // New head with a fresh failure, gate open (checks terminal).
        let mut pr2 = failing_pr();
        pr2.head_sha = "ccc333".into();
        pr2.checks[0].head_sha = "ccc333".into();
        let ev2 = evaluate(&pr2, "me");
        assert_eq!(
            decide(&mut t, &pr2, &ev2, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
    }

    #[test]
    fn stale_state_blocks_everything() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        let mut c = ctx(now);
        c.fresh = false;
        assert!(matches!(
            decide(&mut t, &pr, &ev, &c, DispatchSource::Manual),
            Decision::Wait(_)
        ));
    }

    #[test]
    fn unwritable_head_blocks_everything() {
        let now = Utc::now();
        let mut pr = failing_pr();
        pr.head_can_push = false;
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Manual),
            Decision::Wait(_)
        ));
    }

    #[test]
    fn auto_disabled_blocks_auto_but_not_manual() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        match decide(&mut t, &pr, &ev, &ctx_auto_off(now), DispatchSource::Auto) {
            Decision::Wait(why) => assert!(why.contains("auto resolve disabled"), "{why}"),
            Decision::Dispatch => panic!("auto dispatch while disabled"),
        }
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx_auto_off(now), DispatchSource::Manual),
            Decision::Dispatch
        );
    }

    #[test]
    fn auto_disabled_does_not_exhaust_budget_or_suppress() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 3;
        // Disabled takes precedence over exhaustion bookkeeping: no
        // Exhausted phase, budget/signature state untouched, so
        // re-enabling resumes the same episode exactly as before.
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx_auto_off(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::Active);
        assert_eq!(t.auto_rounds_used, 3);
        assert!(!t.suppress_signature);
        assert_eq!(
            t.last_stop_reason.as_deref(),
            Some("auto resolve disabled (toggle with A or in Settings)")
        );
    }

    #[test]
    fn category_ineligible_waits_with_scope_reason_and_manual_still_dispatches() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        match decide(&mut t, &pr, &ev, &ctx_ineligible(now), DispatchSource::Auto) {
            Decision::Wait(why) => {
                assert_eq!(why, "auto-resolve not enabled for this category")
            }
            Decision::Dispatch => panic!("ineligible category must not auto-dispatch"),
        }
        assert_eq!(
            t.last_stop_reason.as_deref(),
            Some("auto-resolve disabled for this category — scope: CI Failed")
        );
        // Budgets/dedup untouched, no phase change to Exhausted.
        assert_eq!(t.auto_rounds_used, 0);
        assert!(!t.suppress_signature);
        assert_eq!(t.phase, Phase::Active);
        // Manual ignores category eligibility entirely (same ctx).
        assert_eq!(
            decide(
                &mut t,
                &pr,
                &ev,
                &ctx_ineligible(now),
                DispatchSource::Manual
            ),
            Decision::Dispatch
        );
    }

    #[test]
    fn category_ineligible_bookkeeping_still_progresses() {
        let now = Utc::now();
        // Settlement gate opens while ineligible, then waits (mirrors
        // the AUTO-OFF bookkeeping test).
        let mut t = TrackerState::new(42);
        t.phase = Phase::Settling;
        t.settling_started_at = Some(now);
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx_ineligible(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert!(!t.is_settling());
        assert_eq!(t.phase, Phase::Active);
        // An ended episode still restarts on the now-actionable PR.
        let mut t2 = TrackerState::new(42);
        t2.episode_ended = true;
        t2.phase = Phase::WaitingMerge;
        assert!(matches!(
            decide(
                &mut t2,
                &pr,
                &ev,
                &ctx_ineligible(now),
                DispatchSource::Auto
            ),
            Decision::Wait(_)
        ));
        assert!(!t2.episode_ended);
        assert_eq!(t2.episode, 2);
        assert_eq!(t2.phase, Phase::Active);
    }

    #[test]
    fn category_check_sits_between_master_switch_and_budget() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        // Master OFF wins over category (and over budget): reason and
        // phase stay exactly the AUTO-OFF ones.
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 3;
        let both_off = DecideCtx {
            auto_resolve_enabled: false,
            ..ctx_ineligible(now)
        };
        assert!(matches!(
            decide(&mut t, &pr, &ev, &both_off, DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(
            t.last_stop_reason.as_deref(),
            Some("auto resolve disabled (toggle with A or in Settings)")
        );
        assert_eq!(t.phase, Phase::Active, "must not mark Exhausted");
        // Category wins over budget: ineligible + exhausted waits with
        // the category reason, phase untouched, so widening the scope
        // later resumes against the same (still exhausted) budget.
        let mut t2 = TrackerState::new(42);
        t2.auto_rounds_used = 3;
        assert!(matches!(
            decide(
                &mut t2,
                &pr,
                &ev,
                &ctx_ineligible(now),
                DispatchSource::Auto
            ),
            Decision::Wait(_)
        ));
        assert_eq!(
            t2.last_stop_reason.as_deref(),
            Some("auto-resolve disabled for this category — scope: CI Failed")
        );
        assert_eq!(t2.phase, Phase::Active);
        assert_eq!(t2.auto_rounds_used, 3);
        // Eligible + exhausted still exhausts as before.
        let mut t3 = TrackerState::new(42);
        t3.auto_rounds_used = 3;
        assert!(matches!(
            decide(&mut t3, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t3.phase, Phase::Exhausted);
    }

    #[test]
    fn auto_disabled_settlement_and_episode_end_still_progress() {
        let now = Utc::now();
        // Settlement gate opens while auto is off.
        let mut t = TrackerState::new(42);
        t.phase = Phase::Settling;
        t.settling_started_at = Some(now);
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx_auto_off(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert!(!t.is_settling());
        assert_eq!(t.phase, Phase::Active);
        // Clean settled PR still ends its episode while auto is off.
        let pr2 = base_pr();
        let ev2 = evaluate(&pr2, "me");
        assert!(matches!(
            decide(&mut t, &pr2, &ev2, &ctx_auto_off(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert_eq!(t.phase, Phase::WaitingMerge);
        assert!(t.episode_ended);
    }

    #[test]
    fn reset_rounds_clears_budget_suppression_and_unexhausts() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.episode = 2;
        t.auto_rounds_used = 3;
        t.manual_extra_rounds = 2;
        t.suppress_signature = true;
        t.last_signature = Some("aaa111|ci:x".into());
        t.last_dispatch_sha = Some("aaa111".into());
        t.last_dispatch_reasons = vec!["ci:x".into()];
        t.last_stop_reason = Some("auto round budget exhausted (3/3)".into());
        t.phase = Phase::Exhausted;
        t.settling_started_at = Some(now);
        t.settling_new_sha = Some("bbb222".into());
        t.reset_rounds();
        assert_eq!(t.auto_rounds_used, 0);
        assert_eq!(t.manual_extra_rounds, 0);
        assert!(!t.suppress_signature);
        assert_eq!(t.last_signature, None);
        assert_eq!(t.last_stop_reason, None);
        assert_eq!(t.phase, Phase::Active);
        // Same episode, history and settlement fields preserved.
        assert_eq!(t.episode, 2);
        assert!(!t.episode_ended);
        assert_eq!(t.last_dispatch_sha.as_deref(), Some("aaa111"));
        assert_eq!(t.last_dispatch_reasons, vec!["ci:x".to_string()]);
        assert_eq!(t.settling_started_at, Some(now));
        assert_eq!(t.settling_new_sha.as_deref(), Some("bbb222"));
    }

    #[test]
    fn reset_rounds_leaves_other_phases_untouched() {
        for phase in [
            Phase::Active,
            Phase::Settling,
            Phase::WaitingReReview,
            Phase::WaitingMerge,
            Phase::Merged,
            Phase::Closed,
        ] {
            let mut t = TrackerState::new(42);
            t.phase = phase;
            t.auto_rounds_used = 3;
            t.last_stop_reason = Some("keep me".into());
            t.reset_rounds();
            assert_eq!(t.phase, phase, "phase {phase:?} must be preserved");
            assert_eq!(t.auto_rounds_used, 0);
            assert_eq!(
                t.last_stop_reason.as_deref(),
                Some("keep me"),
                "non-Exhausted phases keep their stop reason"
            );
        }
    }

    #[test]
    fn reset_then_decide_auto_dispatches_same_signature_and_resuppresses() {
        let now = Utc::now();
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        let mut t = TrackerState::new(42);
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Auto, sig, &pr.head_sha, &ev.reasons, 3);
        record_outcome(&mut t, &WorkerOutcome::NoChanges, now);
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        // Explicit user reset re-arms the same signature… (the phase is
        // Active, not Exhausted, so the stop reason is kept as history)
        t.reset_rounds();
        assert_eq!(
            t.last_stop_reason.as_deref(),
            Some(WorkerOutcome::NoChanges.stop_reason().as_str())
        );
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Dispatch
        );
        // …and the next no-change outcome suppresses it again.
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Auto, sig, &pr.head_sha, &ev.reasons, 3);
        assert_eq!(t.auto_rounds_used, 1, "reset budget counts the new round");
        record_outcome(&mut t, &WorkerOutcome::NoChanges, now);
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
    }

    #[test]
    fn reset_does_not_clear_settlement_or_hard_gates() {
        let now = Utc::now();
        let mut t = TrackerState::new(42);
        t.auto_rounds_used = 3;
        t.phase = Phase::Exhausted;
        t.reset_rounds();
        // Settlement: preserved verbatim and still blocks both sources.
        t.phase = Phase::Settling;
        t.settling_started_at = Some(now);
        t.settling_new_sha = Some("bbb222".into());
        t.auto_rounds_used = 3;
        let mut gated = failing_pr();
        gated.checks[0].status = CheckStatus::InProgress;
        gated.checks[0].conclusion = Conclusion::Unknown;
        gated.mergeable = Mergeable::Unknown;
        let ev_gated = evaluate(&gated, "me");
        t.reset_rounds();
        assert_eq!(t.phase, Phase::Settling);
        assert_eq!(t.settling_started_at, Some(now));
        assert_eq!(t.settling_new_sha.as_deref(), Some("bbb222"));
        for source in [DispatchSource::Auto, DispatchSource::Manual] {
            assert!(matches!(
                decide(&mut t, &gated, &ev_gated, &ctx(now), source),
                Decision::Wait(_)
            ));
        }
        // Hard gates unchanged: fresh/details/writable/author/auto-off.
        t.phase = Phase::Active;
        let pr = failing_pr();
        let ev = evaluate(&pr, "me");
        t.reset_rounds();
        let mut c = ctx(now);
        c.fresh = false;
        assert!(matches!(
            decide(&mut t, &pr, &ev, &c, DispatchSource::Auto),
            Decision::Wait(_)
        ));
        let mut c = ctx(now);
        c.has_active_worker = true;
        assert!(matches!(
            decide(&mut t, &pr, &ev, &c, DispatchSource::Auto),
            Decision::Wait(_)
        ));
        assert!(matches!(
            decide(&mut t, &pr, &ev, &ctx_auto_off(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        let mut unwritable = failing_pr();
        unwritable.head_can_push = false;
        let ev_u = evaluate(&unwritable, "me");
        assert!(matches!(
            decide(&mut t, &unwritable, &ev_u, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        let mut no_details = failing_pr();
        no_details.details_ok = false;
        let ev_d = evaluate(&no_details, "me");
        assert!(matches!(
            decide(&mut t, &no_details, &ev_d, &ctx(now), DispatchSource::Auto),
            Decision::Wait(_)
        ));
        let mut others = failing_pr();
        others.author = "someone-else".into();
        let ev_o = evaluate(&others, "me");
        for source in [DispatchSource::Auto, DispatchSource::Manual] {
            assert!(matches!(
                decide(&mut t, &others, &ev_o, &ctx(now), source),
                Decision::Wait(_)
            ));
        }
        // Manual against the restored budget counts as an auto round
        // (first-manual rule), proving the budget really is fresh.
        assert_eq!(
            decide(&mut t, &pr, &ev, &ctx(now), DispatchSource::Manual),
            Decision::Dispatch
        );
        let sig = dispatch_signature(&pr.head_sha, &ev.reasons);
        t.record_round_started(DispatchSource::Manual, sig, &pr.head_sha, &ev.reasons, 3);
        assert_eq!(t.auto_rounds_used, 1);
        assert_eq!(t.manual_extra_rounds, 0);
    }
}
