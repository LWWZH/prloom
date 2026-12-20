//! Pure domain model. No TUI/IO dependencies: every function here is
//! deterministic given its inputs, which is what makes the tracking
//! engine unit-testable without GitHub or any worker backend CLI.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryId {
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl RepositoryId {
    pub fn new(host: impl Into<String>, owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            owner: owner.into(),
            name: name.into(),
        }
    }
    pub fn full(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
    #[allow(dead_code)]
    pub fn is_same_repo(&self, owner: &str, name: &str) -> bool {
        self.owner.eq_ignore_ascii_case(owner) && self.name.eq_ignore_ascii_case(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mergeable {
    #[allow(clippy::enum_variant_names)]
    Mergeable,
    Conflicting,
    Unknown,
}

impl Mergeable {
    pub fn from_gh(s: &str) -> Self {
        match s {
            "MERGEABLE" => Mergeable::Mergeable,
            "CONFLICTING" => Mergeable::Conflicting,
            _ => Mergeable::Unknown,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            Mergeable::Mergeable => "MERGEABLE",
            Mergeable::Conflicting => "CONFLICTING",
            Mergeable::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
    #[default]
    None,
}

impl ReviewDecision {
    pub fn from_gh(s: Option<&str>) -> Self {
        match s {
            Some("APPROVED") => ReviewDecision::Approved,
            Some("CHANGES_REQUESTED") => ReviewDecision::ChangesRequested,
            Some("REVIEW_REQUIRED") => ReviewDecision::ReviewRequired,
            _ => ReviewDecision::None,
        }
    }
    pub fn label(&self) -> &'static str {
        match self {
            ReviewDecision::Approved => "APPROVED",
            ReviewDecision::ChangesRequested => "CHANGES_REQUESTED",
            ReviewDecision::ReviewRequired => "REVIEW_REQUIRED",
            ReviewDecision::None => "-",
        }
    }
}

/// Unified completion state for both `CheckRun` and `StatusContext` nodes.
/// Every documented GitHub pending status has its own variant so Details
/// can name the actual state (`queued`, `waiting`, `expected`, …) instead
/// of a bare ellipsis. `Unknown` carries no payload; the raw string is
/// preserved on [`Check::raw_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckStatus {
    Completed,
    Queued,
    InProgress,
    Requested,
    Waiting,
    Pending,
    Expected,
    Unknown,
}

impl CheckStatus {
    /// Map a `CheckRun` GraphQL status (`CheckStatusState`). Anything
    /// unrecognised — including a missing value — is `Unknown`.
    pub fn from_gh_check_run(s: Option<&str>) -> Self {
        match s {
            Some("COMPLETED") => CheckStatus::Completed,
            Some("QUEUED") => CheckStatus::Queued,
            Some("IN_PROGRESS") => CheckStatus::InProgress,
            Some("REQUESTED") => CheckStatus::Requested,
            Some("WAITING") => CheckStatus::Waiting,
            Some("PENDING") => CheckStatus::Pending,
            _ => CheckStatus::Unknown,
        }
    }

    /// Map a `StatusContext` GraphQL state (`StatusState`) to the
    /// unified `(status, conclusion)` pair. `ERROR` keeps mapping to
    /// the failure bucket (actionable `CiFailure`); `EXPECTED`/`PENDING`
    /// stay pending; anything else is `Unknown`.
    pub fn from_gh_status_context(s: Option<&str>) -> (Self, Conclusion) {
        match s {
            Some("SUCCESS") => (CheckStatus::Completed, Conclusion::Success),
            Some("FAILURE") | Some("ERROR") => (CheckStatus::Completed, Conclusion::Failure),
            Some("PENDING") => (CheckStatus::Pending, Conclusion::Unknown),
            Some("EXPECTED") => (CheckStatus::Expected, Conclusion::Unknown),
            _ => (CheckStatus::Unknown, Conclusion::Unknown),
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(
            self,
            CheckStatus::Queued
                | CheckStatus::InProgress
                | CheckStatus::Requested
                | CheckStatus::Waiting
                | CheckStatus::Pending
                | CheckStatus::Expected
        )
    }

    /// Lowercase snake-case word shown in Details listings.
    pub fn label(&self) -> &'static str {
        match self {
            CheckStatus::Completed => "completed",
            CheckStatus::Queued => "queued",
            CheckStatus::InProgress => "in_progress",
            CheckStatus::Requested => "requested",
            CheckStatus::Waiting => "waiting",
            CheckStatus::Pending => "pending",
            CheckStatus::Expected => "expected",
            CheckStatus::Unknown => "unknown",
        }
    }
}

/// The single classification every consumer (engine settlement, UI
/// rendering) derives from a check's `(status, conclusion)` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckClass {
    /// Non-terminal, not actionable (still running / waiting / expected).
    Pending,
    /// Terminal and non-blocking: `SUCCESS`/`SKIPPED`/`NEUTRAL`.
    Passing,
    /// Terminal and actionable: `FAILURE`/`TIMED_OUT`/`STARTUP_FAILURE`/`ERROR`.
    Failing,
    /// Terminal but neither passing nor clean: `ACTION_REQUIRED`,
    /// `CANCELLED`, `STALE`, unknown/missing conclusions and unknown
    /// statuses. Never dispatched on, never ends an episode clean.
    UnusualTerminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Conclusion {
    Success,
    Failure,
    TimedOut,
    StartupFailure,
    Cancelled,
    Skipped,
    Neutral,
    ActionRequired,
    Stale,
    #[default]
    Unknown,
}

impl Conclusion {
    pub fn from_gh(s: &str) -> Self {
        match s {
            "SUCCESS" => Conclusion::Success,
            "FAILURE" => Conclusion::Failure,
            "TIMED_OUT" => Conclusion::TimedOut,
            "STARTUP_FAILURE" => Conclusion::StartupFailure,
            "CANCELLED" => Conclusion::Cancelled,
            "SKIPPED" => Conclusion::Skipped,
            "NEUTRAL" => Conclusion::Neutral,
            "ACTION_REQUIRED" => Conclusion::ActionRequired,
            "STALE" => Conclusion::Stale,
            _ => Conclusion::Unknown,
        }
    }
    /// Failure conclusions that make a completed check actionable.
    /// Pending/non-completed states and cancellations are *not* failures.
    pub fn is_failure(&self) -> bool {
        matches!(
            self,
            Conclusion::Failure | Conclusion::TimedOut | Conclusion::StartupFailure
        )
    }
    /// Conclusions GitHub treats as non-blocking passes.
    pub fn is_passing(&self) -> bool {
        matches!(
            self,
            Conclusion::Success | Conclusion::Skipped | Conclusion::Neutral
        )
    }
    /// Completed conclusions that are terminal but neither passing nor
    /// failing: they must never render as a pass or settle an episode
    /// clean, and they never dispatch a worker.
    pub fn is_unusual_terminal(&self) -> bool {
        matches!(
            self,
            Conclusion::ActionRequired
                | Conclusion::Cancelled
                | Conclusion::Stale
                | Conclusion::Unknown
        )
    }
    /// Lowercase snake-case GitHub word for this conclusion.
    pub fn label(&self) -> &'static str {
        match self {
            Conclusion::Success => "success",
            Conclusion::Failure => "failure",
            Conclusion::TimedOut => "timed_out",
            Conclusion::StartupFailure => "startup_failure",
            Conclusion::Cancelled => "cancelled",
            Conclusion::Skipped => "skipped",
            Conclusion::Neutral => "neutral",
            Conclusion::ActionRequired => "action_required",
            Conclusion::Stale => "stale",
            Conclusion::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    pub conclusion: Conclusion,
    pub head_sha: String,
    pub completed_at: Option<DateTime<Utc>>,
    /// Raw GitHub status/conclusion/state string, preserved only when
    /// it was not a recognised documented value (future/unknown values,
    /// or a missing conclusion on a completed check). `None` for every
    /// recognised value. `Check` is never persisted to `state.json`;
    /// `serde(default)` keeps any ad-hoc deserialization tolerant.
    #[serde(default)]
    pub raw_state: Option<String>,
}

impl Check {
    /// The one classification for this check (see [`CheckClass`]).
    pub fn classification(&self) -> CheckClass {
        if self.status.is_pending() {
            return CheckClass::Pending;
        }
        match self.status {
            CheckStatus::Unknown => CheckClass::UnusualTerminal,
            // Only `Completed` reaches here (pending handled above).
            _ => {
                if self.conclusion.is_failure() {
                    CheckClass::Failing
                } else if self.conclusion.is_passing() {
                    CheckClass::Passing
                } else if self.conclusion.is_unusual_terminal() {
                    CheckClass::UnusualTerminal
                } else {
                    // Unreachable: the three predicates cover every variant.
                    CheckClass::UnusualTerminal
                }
            }
        }
    }

    /// The actual state word for Details listings: the pending status
    /// word while pending, the conclusion word when completed, and
    /// `unknown: <raw>` (or just `unknown`) for unrecognised values.
    pub fn state_word(&self) -> String {
        match self.classification() {
            CheckClass::Pending => self.status.label().to_string(),
            CheckClass::Passing | CheckClass::Failing => self.conclusion.label().to_string(),
            CheckClass::UnusualTerminal => {
                if self.status == CheckStatus::Unknown || self.conclusion == Conclusion::Unknown {
                    match self.raw_state.as_deref() {
                        Some(raw) if !raw.is_empty() => format!("unknown: {raw}"),
                        _ => "unknown".to_string(),
                    }
                } else {
                    self.conclusion.label().to_string()
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewInfo {
    pub id: String,
    pub author: String,
    pub author_type: String,
    pub state: String,
    pub commit_id: String,
    pub submitted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewThreadInfo {
    pub id: String,
    pub author: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub is_author_comment: bool,
    /// Commit the thread\'s first comment was made against, when known.
    pub associated_sha: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullRequestSnapshot {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub author: String,
    pub is_draft: bool,
    pub state: PrState,
    pub head_sha: String,
    pub head_ref: String,
    pub head_owner: Option<String>,
    pub head_repo: Option<String>,
    /// Whether @me may write to the head repository (see spec §10.7).
    pub head_can_push: bool,
    pub base_ref: String,
    pub mergeable: Mergeable,
    pub merge_state_status: String,
    pub review_decision: ReviewDecision,
    pub checks: Vec<Check>,
    pub reviews: Vec<ReviewInfo>,
    pub threads: Vec<ReviewThreadInfo>,
    pub updated_at: Option<DateTime<Utc>>,
    pub fetched_at: DateTime<Utc>,
    /// False when per-PR detail fetch (threads/permissions) failed.
    /// Such a snapshot may be displayed but must never drive a dispatch.
    pub details_ok: bool,
}

impl PullRequestSnapshot {
    pub fn is_open(&self) -> bool {
        self.state == PrState::Open
    }
    pub fn current_checks(&self) -> impl Iterator<Item = &Check> {
        self.checks
            .iter()
            .filter(move |c| c.head_sha == self.head_sha)
    }
    pub fn failed_current_checks(&self) -> Vec<&Check> {
        self.current_checks()
            .filter(|c| c.classification() == CheckClass::Failing)
            .collect()
    }
    pub fn has_pending_current_checks(&self) -> bool {
        self.current_checks()
            .any(|c| c.classification() == CheckClass::Pending)
    }
    /// No pending checks on the current head. Unusual-terminal and
    /// unknown-status checks count as terminal here (the settlement
    /// gate may open for a genuine failure); *clean* is the separate
    /// [`Self::all_current_checks_passing`] predicate.
    pub fn all_current_checks_terminal(&self) -> bool {
        self.current_checks()
            .all(|c| c.classification() != CheckClass::Pending)
    }
    pub fn unusual_current_checks(&self) -> Vec<&Check> {
        self.current_checks()
            .filter(|c| c.classification() == CheckClass::UnusualTerminal)
            .collect()
    }
    pub fn has_unusual_current_checks(&self) -> bool {
        self.current_checks()
            .any(|c| c.classification() == CheckClass::UnusualTerminal)
    }
    /// Every current-head check is passing (`SUCCESS`/`SKIPPED`/`NEUTRAL`).
    /// Vacuously true for an empty rollup: no checks means nothing is
    /// blocking, which pins the pre-existing clean-settle behaviour
    /// (the UI still shows a distinct no-checks marker, never `✓0`).
    pub fn all_current_checks_passing(&self) -> bool {
        self.current_checks()
            .all(|c| c.classification() == CheckClass::Passing)
    }
    /// The unusual check that names the PR's situation, by precedence
    /// `ACTION_REQUIRED` > `CANCELLED` > `STALE` > unknown.
    pub fn dominant_unusual_check(&self) -> Option<&Check> {
        let unusual = self.unusual_current_checks();
        for want in [
            Conclusion::ActionRequired,
            Conclusion::Cancelled,
            Conclusion::Stale,
        ] {
            if let Some(c) = unusual
                .iter()
                .find(|c| c.status == CheckStatus::Completed && c.conclusion == want)
            {
                return Some(c);
            }
        }
        unusual.first().copied()
    }
    pub fn has_current_request_changes(&self) -> bool {
        self.review_decision == ReviewDecision::ChangesRequested
            && self
                .reviews
                .iter()
                .any(|r| r.state == "CHANGES_REQUESTED" && r.commit_id == self.head_sha)
    }
    /// Spec §7D: an old Request-Changes decision carried over onto a new
    /// head. Not actionable; the PR waits for re-review instead.
    pub fn has_review_carry_over(&self) -> bool {
        self.review_decision == ReviewDecision::ChangesRequested
            && !self.has_current_request_changes()
    }
    pub fn effective_threads(&self) -> Vec<&ReviewThreadInfo> {
        self.threads
            .iter()
            .filter(|t| {
                if t.is_resolved || t.is_outdated || t.is_author_comment {
                    return false;
                }
                if t.author == self.author {
                    return false;
                }
                match &t.associated_sha {
                    Some(sha) => sha == &self.head_sha,
                    // GitHub only keeps a thread non-outdated on the current
                    // diff; unknown SHA + not outdated => still current.
                    None => true,
                }
            })
            .collect()
    }
}

/// One concrete reason a PR needs worker attention. Every variant is
/// identifiable, recordable and deduplicable (spec §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash, PartialOrd, Ord)]
pub enum ActionableReason {
    Conflict,
    CiFailure {
        check_name: String,
        check_id: Option<String>,
    },
    ReviewChanges {
        review_id: Option<String>,
    },
    ReviewThread {
        thread_id: String,
        author: String,
    },
}

impl ActionableReason {
    /// Canonical key used in dispatch signatures.
    pub fn key(&self) -> String {
        match self {
            ActionableReason::Conflict => "conflict".to_string(),
            ActionableReason::CiFailure { check_name, .. } => format!("ci:{check_name}"),
            ActionableReason::ReviewChanges { .. } => "review:changes_requested".to_string(),
            ActionableReason::ReviewThread { thread_id, .. } => format!("thread:{thread_id}"),
        }
    }
    /// Coarse category shown in the worker prompt / dashboard.
    pub fn category(&self) -> &'static str {
        match self {
            ActionableReason::Conflict => "conflict",
            ActionableReason::CiFailure { .. } => "CI failures",
            ActionableReason::ReviewChanges { .. } | ActionableReason::ReviewThread { .. } => {
                "reviews"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Evaluation {
    pub reasons: Vec<ActionableReason>,
    pub carry_over: bool,
}

impl Evaluation {
    pub fn is_actionable(&self) -> bool {
        !self.reasons.is_empty()
    }
    pub fn categories(&self) -> Vec<&'static str> {
        let mut seen: BTreeSet<&'static str> = BTreeSet::new();
        let mut out = Vec::new();
        for r in &self.reasons {
            if seen.insert(r.category()) {
                out.push(r.category());
            }
        }
        out
    }
    pub fn reason_keys(&self) -> Vec<String> {
        self.reasons.iter().map(|r| r.key()).collect()
    }
}

/// Pure actionable evaluation (spec §7). The caller supplies @me's login;
/// PRs not authored by @me are never actionable here.
pub fn evaluate(pr: &PullRequestSnapshot, me: &str) -> Evaluation {
    let mut reasons = Vec::new();
    if pr.is_open() && pr.author == me {
        if pr.mergeable == Mergeable::Conflicting {
            reasons.push(ActionableReason::Conflict);
        }
        for c in pr.failed_current_checks() {
            reasons.push(ActionableReason::CiFailure {
                check_name: c.name.clone(),
                check_id: None,
            });
        }
        if pr.has_current_request_changes() {
            let id = pr
                .reviews
                .iter()
                .find(|r| r.state == "CHANGES_REQUESTED" && r.commit_id == pr.head_sha)
                .map(|r| r.id.clone());
            reasons.push(ActionableReason::ReviewChanges { review_id: id });
        }
        for t in pr.effective_threads() {
            reasons.push(ActionableReason::ReviewThread {
                thread_id: t.id.clone(),
                author: t.author.clone(),
            });
        }
    }
    Evaluation {
        reasons,
        carry_over: pr.has_review_carry_over(),
    }
}

/// Dispatch signature: head SHA + canonicalised reason set (spec §9.5).
pub fn dispatch_signature(head_sha: &str, reasons: &[ActionableReason]) -> String {
    let mut keys: BTreeSet<String> = reasons.iter().map(|r| r.key()).collect();
    let joined = keys
        .iter()
        .map(|k| k.as_str())
        .collect::<Vec<_>>()
        .join(",");
    keys.clear();
    format!("{head_sha}|{joined}")
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    pub fn base_pr() -> PullRequestSnapshot {
        PullRequestSnapshot {
            number: 42,
            title: "Fix the thing".into(),
            url: "https://github.com/me/repo/pull/42".into(),
            author: "me".into(),
            is_draft: false,
            state: PrState::Open,
            head_sha: "aaa111".into(),
            head_ref: "fix-thing".into(),
            head_owner: Some("me".into()),
            head_repo: Some("repo".into()),
            head_can_push: true,
            base_ref: "main".into(),
            mergeable: Mergeable::Mergeable,
            merge_state_status: "CLEAN".into(),
            review_decision: ReviewDecision::None,
            checks: vec![],
            reviews: vec![],
            threads: vec![],
            updated_at: None,
            fetched_at: Utc::now(),
            details_ok: true,
        }
    }

    pub fn check(name: &str, sha: &str, status: CheckStatus, conclusion: Conclusion) -> Check {
        Check {
            name: name.into(),
            status,
            conclusion,
            head_sha: sha.into(),
            completed_at: None,
            raw_state: None,
        }
    }

    pub fn check_raw(
        name: &str,
        sha: &str,
        status: CheckStatus,
        conclusion: Conclusion,
        raw_state: Option<&str>,
    ) -> Check {
        let mut c = check(name, sha, status, conclusion);
        c.raw_state = raw_state.map(str::to_string);
        c
    }

    pub fn thread(id: &str, author: &str, sha: Option<&str>) -> ReviewThreadInfo {
        ReviewThreadInfo {
            id: id.into(),
            author: author.into(),
            is_resolved: false,
            is_outdated: false,
            is_author_comment: false,
            associated_sha: sha.map(|s| s.to_string()),
            path: Some("src/main.rs".into()),
        }
    }

    pub fn review(author: &str, state: &str, sha: &str) -> ReviewInfo {
        ReviewInfo {
            id: format!("rev-{author}-{sha}"),
            author: author.into(),
            author_type: "User".into(),
            state: state.into(),
            commit_id: sha.into(),
            submitted_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn clean_pr_not_actionable() {
        let pr = base_pr();
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn conflicting_is_actionable() {
        let mut pr = base_pr();
        pr.mergeable = Mergeable::Conflicting;
        let ev = evaluate(&pr, "me");
        assert!(ev.reasons.contains(&ActionableReason::Conflict));
    }

    #[test]
    fn unknown_mergeable_is_not_conflict() {
        let mut pr = base_pr();
        pr.mergeable = Mergeable::Unknown;
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn current_sha_failed_check_is_actionable() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        let ev = evaluate(&pr, "me");
        assert!(
            ev.reasons
                .iter()
                .any(|r| matches!(r, ActionableReason::CiFailure { .. }))
        );
    }

    #[test]
    fn pending_check_is_not_actionable() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::InProgress,
            Conclusion::Unknown,
        ));
        assert!(!evaluate(&pr, "me").is_actionable());
        assert!(pr.has_pending_current_checks());
        assert!(!pr.all_current_checks_terminal());
    }

    #[test]
    fn old_sha_failed_check_is_not_actionable() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "old999",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn cancelled_check_is_not_a_failure() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Cancelled,
        ));
        assert!(!evaluate(&pr, "me").is_actionable());
        // …but it is terminal-unusual: not passing, not clean.
        assert_eq!(pr.checks[0].classification(), CheckClass::UnusualTerminal);
        assert!(pr.all_current_checks_terminal());
        assert!(!pr.all_current_checks_passing());
        assert!(pr.has_unusual_current_checks());
    }

    #[test]
    fn conclusion_from_gh_table() {
        for (raw, want, label) in [
            ("SUCCESS", Conclusion::Success, "success"),
            ("FAILURE", Conclusion::Failure, "failure"),
            ("TIMED_OUT", Conclusion::TimedOut, "timed_out"),
            (
                "STARTUP_FAILURE",
                Conclusion::StartupFailure,
                "startup_failure",
            ),
            ("CANCELLED", Conclusion::Cancelled, "cancelled"),
            ("SKIPPED", Conclusion::Skipped, "skipped"),
            ("NEUTRAL", Conclusion::Neutral, "neutral"),
            (
                "ACTION_REQUIRED",
                Conclusion::ActionRequired,
                "action_required",
            ),
            ("STALE", Conclusion::Stale, "stale"),
            ("SOME_FUTURE_VALUE", Conclusion::Unknown, "unknown"),
            ("", Conclusion::Unknown, "unknown"),
        ] {
            let c = Conclusion::from_gh(raw);
            assert_eq!(c, want, "from_gh({raw:?})");
            assert_eq!(c.label(), label, "label({raw:?})");
        }
        for c in [
            Conclusion::Failure,
            Conclusion::TimedOut,
            Conclusion::StartupFailure,
        ] {
            assert!(
                c.is_failure() && !c.is_passing() && !c.is_unusual_terminal(),
                "{c:?}"
            );
        }
        for c in [
            Conclusion::Success,
            Conclusion::Skipped,
            Conclusion::Neutral,
        ] {
            assert!(
                c.is_passing() && !c.is_failure() && !c.is_unusual_terminal(),
                "{c:?}"
            );
        }
        for c in [
            Conclusion::ActionRequired,
            Conclusion::Cancelled,
            Conclusion::Stale,
            Conclusion::Unknown,
        ] {
            assert!(
                c.is_unusual_terminal() && !c.is_failure() && !c.is_passing(),
                "{c:?}"
            );
        }
    }

    #[test]
    fn checkrun_status_from_gh_table() {
        for (raw, want, label) in [
            (Some("COMPLETED"), CheckStatus::Completed, "completed"),
            (Some("QUEUED"), CheckStatus::Queued, "queued"),
            (Some("IN_PROGRESS"), CheckStatus::InProgress, "in_progress"),
            (Some("REQUESTED"), CheckStatus::Requested, "requested"),
            (Some("WAITING"), CheckStatus::Waiting, "waiting"),
            (Some("PENDING"), CheckStatus::Pending, "pending"),
            (Some("SOME_FUTURE_STATUS"), CheckStatus::Unknown, "unknown"),
            (Some(""), CheckStatus::Unknown, "unknown"),
            (None, CheckStatus::Unknown, "unknown"),
        ] {
            let s = CheckStatus::from_gh_check_run(raw);
            assert_eq!(s, want, "from_gh_check_run({raw:?})");
            assert_eq!(s.label(), label, "label({raw:?})");
            assert_eq!(s.is_pending(), want.is_pending());
        }
        assert!(!CheckStatus::Completed.is_pending());
        assert!(CheckStatus::Waiting.is_pending());
        assert!(!CheckStatus::Unknown.is_pending());
    }

    #[test]
    fn status_context_from_gh_table() {
        for (raw, want_status, want_conclusion, want_class) in [
            (
                Some("SUCCESS"),
                CheckStatus::Completed,
                Conclusion::Success,
                CheckClass::Passing,
            ),
            (
                Some("FAILURE"),
                CheckStatus::Completed,
                Conclusion::Failure,
                CheckClass::Failing,
            ),
            (
                Some("ERROR"),
                CheckStatus::Completed,
                Conclusion::Failure,
                CheckClass::Failing,
            ),
            (
                Some("PENDING"),
                CheckStatus::Pending,
                Conclusion::Unknown,
                CheckClass::Pending,
            ),
            (
                Some("EXPECTED"),
                CheckStatus::Expected,
                Conclusion::Unknown,
                CheckClass::Pending,
            ),
            (
                Some("FUTURE_STATE"),
                CheckStatus::Unknown,
                Conclusion::Unknown,
                CheckClass::UnusualTerminal,
            ),
            (
                Some(""),
                CheckStatus::Unknown,
                Conclusion::Unknown,
                CheckClass::UnusualTerminal,
            ),
            (
                None,
                CheckStatus::Unknown,
                Conclusion::Unknown,
                CheckClass::UnusualTerminal,
            ),
        ] {
            let (status, conclusion) = CheckStatus::from_gh_status_context(raw);
            assert_eq!(
                (status, conclusion),
                (want_status, want_conclusion),
                "{raw:?}"
            );
            let c = check("ctx", "aaa111", status, conclusion);
            assert_eq!(c.classification(), want_class, "{raw:?}");
        }
        // ERROR keeps the actionable failure behaviour.
        let (status, conclusion) = CheckStatus::from_gh_status_context(Some("ERROR"));
        let mut pr = base_pr();
        pr.checks
            .push(check("legacy", "aaa111", status, conclusion));
        assert!(
            evaluate(&pr, "me")
                .reasons
                .iter()
                .any(|r| matches!(r, ActionableReason::CiFailure { .. }))
        );
    }

    #[test]
    fn completed_conclusion_classification_table() {
        for (conclusion, want) in [
            (Conclusion::Success, CheckClass::Passing),
            (Conclusion::Skipped, CheckClass::Passing),
            (Conclusion::Neutral, CheckClass::Passing),
            (Conclusion::Failure, CheckClass::Failing),
            (Conclusion::TimedOut, CheckClass::Failing),
            (Conclusion::StartupFailure, CheckClass::Failing),
            (Conclusion::ActionRequired, CheckClass::UnusualTerminal),
            (Conclusion::Cancelled, CheckClass::UnusualTerminal),
            (Conclusion::Stale, CheckClass::UnusualTerminal),
            (Conclusion::Unknown, CheckClass::UnusualTerminal),
        ] {
            let c = check("ci", "aaa111", CheckStatus::Completed, conclusion);
            assert_eq!(c.classification(), want, "{conclusion:?}");
            assert_eq!(c.state_word(), conclusion.label(), "{conclusion:?}");
        }
        // Pending statuses classify Pending regardless of conclusion.
        for status in [
            CheckStatus::Queued,
            CheckStatus::InProgress,
            CheckStatus::Requested,
            CheckStatus::Waiting,
            CheckStatus::Pending,
            CheckStatus::Expected,
        ] {
            let c = check("ci", "aaa111", status, Conclusion::Unknown);
            assert_eq!(c.classification(), CheckClass::Pending, "{status:?}");
            assert_eq!(c.state_word(), status.label(), "{status:?}");
        }
        // Unknown status is unusual-terminal even with a known conclusion.
        let c = check("ci", "aaa111", CheckStatus::Unknown, Conclusion::Success);
        assert_eq!(c.classification(), CheckClass::UnusualTerminal);
    }

    #[test]
    fn unusual_and_passing_checks_are_not_actionable() {
        for conclusion in [
            Conclusion::ActionRequired,
            Conclusion::Cancelled,
            Conclusion::Stale,
            Conclusion::Skipped,
            Conclusion::Neutral,
            Conclusion::Success,
        ] {
            let mut pr = base_pr();
            pr.checks
                .push(check("ci", "aaa111", CheckStatus::Completed, conclusion));
            assert!(!evaluate(&pr, "me").is_actionable(), "{conclusion:?}");
        }
        // Unknown conclusion (future/missing) with raw preserved.
        let mut pr = base_pr();
        pr.checks.push(check_raw(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Unknown,
            Some("FUTURE_X"),
        ));
        assert!(!evaluate(&pr, "me").is_actionable());
        assert_eq!(pr.checks[0].state_word(), "unknown: FUTURE_X");
        assert_eq!(
            pr.dominant_unusual_check().map(|c| c.name.as_str()),
            Some("ci")
        );
    }

    #[test]
    fn unknown_status_preserves_raw_and_is_unusual() {
        let c = check_raw(
            "ci",
            "aaa111",
            CheckStatus::Unknown,
            Conclusion::Unknown,
            Some("PAUSED_NEW"),
        );
        assert_eq!(c.classification(), CheckClass::UnusualTerminal);
        assert_eq!(c.state_word(), "unknown: PAUSED_NEW");
        // Missing/empty raw still renders a word, never a pass.
        let c = check("ci", "aaa111", CheckStatus::Completed, Conclusion::Unknown);
        assert_eq!(c.state_word(), "unknown");
        let c = check_raw(
            "ci",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Unknown,
            Some(""),
        );
        assert_eq!(c.state_word(), "unknown");
    }

    #[test]
    fn snapshot_terminal_and_passing_predicates() {
        // Empty rollup: vacuously terminal and passing (pinned).
        let pr = base_pr();
        assert!(pr.all_current_checks_terminal());
        assert!(pr.all_current_checks_passing());
        assert!(!pr.has_pending_current_checks());
        assert!(!pr.has_unusual_current_checks());
        // Passing + unusual: terminal, not passing, not pending.
        let mut pr = base_pr();
        pr.checks.push(check(
            "ok",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Success,
        ));
        pr.checks.push(check(
            "skip",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Skipped,
        ));
        pr.checks.push(check(
            "stuck",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Stale,
        ));
        assert!(pr.all_current_checks_terminal());
        assert!(!pr.all_current_checks_passing());
        assert!(!pr.has_pending_current_checks());
        assert_eq!(pr.unusual_current_checks().len(), 1);
        assert_eq!(
            pr.dominant_unusual_check().map(|c| c.name.as_str()),
            Some("stuck")
        );
        // Pending dominates terminality.
        pr.checks.push(check(
            "run",
            "aaa111",
            CheckStatus::Waiting,
            Conclusion::Unknown,
        ));
        assert!(!pr.all_current_checks_terminal());
        assert!(pr.has_pending_current_checks());
    }

    #[test]
    fn dominant_unusual_precedence() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "old-stale",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Stale,
        ));
        pr.checks.push(check(
            "can",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Cancelled,
        ));
        assert_eq!(
            pr.dominant_unusual_check().map(|c| c.name.as_str()),
            Some("can")
        );
        pr.checks.push(check(
            "gate",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::ActionRequired,
        ));
        assert_eq!(
            pr.dominant_unusual_check().map(|c| c.name.as_str()),
            Some("gate")
        );
    }

    #[test]
    fn current_sha_request_changes_is_actionable() {
        let mut pr = base_pr();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
        let ev = evaluate(&pr, "me");
        assert!(
            ev.reasons
                .iter()
                .any(|r| matches!(r, ActionableReason::ReviewChanges { .. }))
        );
        assert!(!ev.carry_over);
    }

    #[test]
    fn old_sha_request_changes_is_carry_over_not_actionable() {
        let mut pr = base_pr();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "old999"));
        let ev = evaluate(&pr, "me");
        assert!(!ev.is_actionable());
        assert!(ev.carry_over);
    }

    #[test]
    fn unresolved_thread_is_actionable() {
        let mut pr = base_pr();
        pr.threads.push(thread("t1", "rev", Some("aaa111")));
        assert!(evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn resolved_thread_is_not_actionable() {
        let mut pr = base_pr();
        let mut t = thread("t1", "rev", Some("aaa111"));
        t.is_resolved = true;
        pr.threads.push(t);
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn outdated_thread_is_not_actionable() {
        let mut pr = base_pr();
        let mut t = thread("t1", "rev", Some("aaa111"));
        t.is_outdated = true;
        pr.threads.push(t);
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn author_comment_thread_is_not_actionable() {
        let mut pr = base_pr();
        let mut t = thread("t1", "me", Some("aaa111"));
        t.is_author_comment = true;
        pr.threads.push(t);
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn bot_thread_is_actionable() {
        let mut pr = base_pr();
        pr.threads
            .push(thread("t1", "dependabot[bot]", Some("aaa111")));
        assert!(evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn old_sha_thread_is_not_actionable() {
        let mut pr = base_pr();
        pr.threads.push(thread("t1", "rev", Some("old999")));
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn other_users_pr_is_never_actionable() {
        let mut pr = base_pr();
        pr.author = "someone-else".into();
        pr.mergeable = Mergeable::Conflicting;
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn closed_pr_is_never_actionable() {
        let mut pr = base_pr();
        pr.state = PrState::Merged;
        pr.mergeable = Mergeable::Conflicting;
        assert!(!evaluate(&pr, "me").is_actionable());
    }

    #[test]
    fn signature_is_canonical() {
        let a = vec![
            ActionableReason::CiFailure {
                check_name: "ci".into(),
                check_id: None,
            },
            ActionableReason::Conflict,
        ];
        let b: Vec<_> = a.iter().rev().cloned().collect();
        assert_eq!(dispatch_signature("aaa", &a), dispatch_signature("aaa", &b));
        assert_ne!(dispatch_signature("aaa", &a), dispatch_signature("bbb", &a));
    }
}
