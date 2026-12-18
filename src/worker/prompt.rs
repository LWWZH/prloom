use crate::domain::Evaluation;

/// Minimal worker prompt (spec §10.6): only the PR number and the
/// actionable *categories*. No CI logs, review text or any other
/// untrusted GitHub content is ever interpolated — the agent must
/// investigate the PR itself inside the worktree.
pub fn build_prompt(pr_number: u64, ev: &Evaluation) -> String {
    let cats = ev.categories();
    let joined = if cats.is_empty() {
        "issues".to_string()
    } else {
        cats.join(", ")
    };
    format!("Resolve PR #{pr_number}: {joined}")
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
        assert_eq!(p, "Resolve PR #42: conflict, CI failures, reviews");
        assert!(!p.contains("SECRET"));
        assert!(!p.contains("aaa111"));
    }
}
