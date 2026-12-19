use crate::domain::Evaluation;

/// Static one-pass scope suffix for the worker prompt. Every word
/// here is a trusted constant defined in this file — no GitHub
/// content is ever interpolated. It bounds the worker to a single
/// fix pass in its worktree so it exits instead of duplicating
/// Prloom's own CI/review/settlement tracking (the engine
/// redispatches a fresh round when the new head settles actionable).
const ONE_PASS_SCOPE: &str = "\n\nOne pass only, in this worktree: investigate the listed \
categories on the current PR head and fix them in code; run local tests/build/lint to verify \
your change. When done — or if you conclude no fix is possible — stop and end your turn \
immediately, leaving your changes committed or uncommitted in the worktree; Prloom will \
commit, push, and verify the remote itself. Do NOT wait for, watch, poll, or sleep on CI \
checks, reviews, mergeability, or PR state after your change (no `gh pr checks --watch`, \
no sleep/poll loops, no event listeners), and do not re-check the PR once finished. Do not \
merge, approve, comment on the PR, reply to reviews, resolve review threads, or edit \
labels or the PR body — code changes only. Prloom tracks CI, reviews, and settlement \
afterwards and will dispatch a fresh worker round if needed; your job ends when this fix \
pass ends — exit now.";

/// Minimal worker prompt (spec §10.6): first line is only the PR
/// number and the actionable *categories*. No CI logs, review text
/// or any other untrusted GitHub content is ever interpolated —
/// the agent must investigate the PR itself inside the worktree.
/// The static [`ONE_PASS_SCOPE`] suffix then bounds that work to
/// one pass ending in immediate exit (see its doc comment).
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
            "ci",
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
        // Static one-pass scope: fix in code, then exit — Prloom
        // does the CI/review/settlement tracking afterwards.
        assert!(p.contains("One pass only"));
        assert!(p.contains("Do NOT wait for, watch, poll, or sleep on CI"));
        assert!(p.contains("code changes only"));
        assert!(p.contains("exit now"));
        assert!(!p.contains("SECRET"));
        assert!(!p.contains("aaa111"));
    }
}
