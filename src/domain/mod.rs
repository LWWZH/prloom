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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckStatus {
    Completed,
    NotCompleted,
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
    #[allow(dead_code)]
    pub fn label(&self) -> String {
        format!("{:?}", self).to_uppercase()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    pub conclusion: Conclusion,
    pub head_sha: String,
    pub completed_at: Option<DateTime<Utc>>,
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
            .filter(|c| c.status == CheckStatus::Completed && c.conclusion.is_failure())
            .collect()
    }
    pub fn has_pending_current_checks(&self) -> bool {
        self.current_checks()
            .any(|c| c.status == CheckStatus::NotCompleted)
    }
    pub fn all_current_checks_terminal(&self) -> bool {
        self.current_checks()
            .all(|c| c.status == CheckStatus::Completed)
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
        }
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
        assert!(ev
            .reasons
            .iter()
            .any(|r| matches!(r, ActionableReason::CiFailure { .. })));
    }

    #[test]
    fn pending_check_is_not_actionable() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "ci",
            "aaa111",
            CheckStatus::NotCompleted,
            Conclusion::Unknown,
        ));
        assert!(!evaluate(&pr, "me").is_actionable());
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
    }

    #[test]
    fn current_sha_request_changes_is_actionable() {
        let mut pr = base_pr();
        pr.review_decision = ReviewDecision::ChangesRequested;
        pr.reviews
            .push(review("rev", "CHANGES_REQUESTED", "aaa111"));
        let ev = evaluate(&pr, "me");
        assert!(ev
            .reasons
            .iter()
            .any(|r| matches!(r, ActionableReason::ReviewChanges { .. })));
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
