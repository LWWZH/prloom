use crate::domain::Evaluation;

/// Static one-pass scope suffix for the worker prompt. Every word
/// here is a trusted constant defined in this file — no GitHub
/// content is ever interpolated. It bounds the worker to a single
/// fix pass in its worktree, ending when its turn ends. Finalised
/// per #42: it carries no Prloom internal bookkeeping (no rounds,
/// budgets, episodes, settlement, or dispatch mechanics) — only
/// what the worker needs to fix, verify locally, and stop. The
/// sole Prloom mention is functional: leftovers are committed and
/// pushed by Prloom, so the worker need not push itself.
const ONE_PASS_SCOPE: &str = "\n\nOne pass only, in this worktree: investigate the listed \
categories on the current PR head and fix them in code; verify locally (tests/build/lint) \
as appropriate. When done — or if no fix is possible — stop and end your turn, leaving \
changes committed or uncommitted; Prloom will commit and push any leftovers. Do not wait \
for, watch, poll, or sleep on CI, reviews, mergeability, or PR state, and do not re-check \
the PR afterwards. Code changes only — do not merge, approve, comment, reply to reviews, \
resolve threads, or edit labels or the PR body.";

/// Minimal worker prompt (spec §10.6): first line is only the PR
/// number and the actionable *categories*. No CI logs, review text
/// or any other untrusted GitHub content is ever interpolated —
/// the agent must investigate the PR itself inside the worktree.
/// The static [`ONE_PASS_SCOPE`] suffix then bounds that work to
/// one pass ending when the worker's turn ends (see its doc).
pub fn build_prompt(pr_number: u64, ev: &Evaluation) -> String {
    let cats = ev.categories();
    let joined = if cats.is_empty() {
        "issues".to_string()
    } else {
        cats.join(", ")
    };
    format!("Resolve PR #{pr_number}: {joined}{ONE_PASS_SCOPE}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::test_support::*;
    use crate::domain::*;

    #[test]
    fn prompt_contains_only_number_and_categories() {
        let mut pr = base_pr();
        pr.checks.push(check(
            "SECRET-CHECK-NAME",
            "aaa111",
            CheckStatus::Completed,
            Conclusion::Failure,
        ));
        pr.mergeable = Mergeable::Conflicting;
        pr.threads
            .push(thread("SECRET-THREAD-TEXT", "rev", Some("aaa111")));
        let ev = evaluate(&pr, "me");
        let p = build_prompt(42, &ev);
        // First line is unchanged: number + categories only.
        assert!(p.starts_with("Resolve PR #42: conflict, CI failures, reviews\n"));
        // Static one-pass scope (#42): fix in code, verify locally,
        // stop — with the essential prohibitions retained.
        assert!(p.contains("One pass only"));
        assert!(p.contains("verify locally (tests/build/lint)"));
        assert!(p.contains("stop and end your turn"));
        assert!(p.contains("Do not wait for, watch, poll, or sleep on CI"));
        assert!(p.contains("do not re-check the PR afterwards"));
        assert!(p.contains("Code changes only"));
        assert!(p.contains("do not merge, approve, comment, reply to reviews, resolve threads"));
        // No internal bookkeeping leaks into the prompt (#42): no
        // rounds, budgets, episodes, settlement, or dispatch
        // mechanics — the worker cannot act on any of it.
        for forbidden in [
            "round",
            "settlement",
            "dispatch",
            "budget",
            "episode",
            "signature",
            "suppress",
            "exit now",
            "fresh worker",
        ] {
            assert!(
                !p.contains(forbidden),
                "{forbidden} must not appear in prompt: {p:?}"
            );
        }
        // No untrusted GitHub content is ever interpolated.
        assert!(!p.contains("SECRET"));
        assert!(!p.contains("aaa111"));
    }
}
