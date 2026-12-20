# Security policy

## Supported versions

Prloom is pre-1.0. Security fixes land on `main` and ship in the next
release; older tags are not patched.

| Version | Supported |
|---|---|
| Latest release (currently `0.1.x`), plus unreleased `main` | ✅ |
| older tags | ❌ |

## Reporting a vulnerability

Please **do not** open a public issue for security problems. Use GitHub's
private vulnerability reporting:

<https://github.com/LWWZH/prloom/security/advisories/new>

Include, as far as you can:

- a description of the problem and its impact,
- affected version(s),
- steps to reproduce (redacting tokens, private repository/PR content,
  and personal data),
- any logs or proof-of-concept output that does not expose live credentials.

Reports are reviewed on a best-effort basis by the maintainer; please allow
reasonable time for a fix before disclosing details publicly.

## Scope notes

Prloom runs with the user's own `git`/`gh` credentials and can commit and
push to PR head branches, so reports are especially welcome for:

- prompt-injection paths that could make a worker act on untrusted PR/CI
  text beyond its intended scope,
- push-target escapes (pushing anywhere other than the PR's own head
  repository and ref),
- credential or token leakage into logs, prompts, or persisted state,
- dispatch-gate bypasses that could make Prloom act on stale or
  non-actionable PR state.
