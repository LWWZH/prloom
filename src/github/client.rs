//! GitHub access exclusively through the authenticated `gh` CLI.
//!
//! PR list data comes from `gh pr list --json`; review threads and head
//! repo permissions (unavailable there) come from one GraphQL query per
//! PR via `gh api graphql`. Per-PR detail failures mark that snapshot
//! `details_ok = false` instead of failing the whole refresh.

use crate::command::{CommandRunner, CommandSpec};
use crate::domain::*;
use crate::error::{PrloomError, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const LIST_FIELDS: &str = "number,title,url,author,isDraft,state,headRefName,headRefOid,headRepository,headRepositoryOwner,isCrossRepository,maintainerCanModify,baseRefName,mergeable,mergeStateStatus,reviewDecision,reviews,statusCheckRollup,updatedAt";

/// Bulk list fetching is split into three light queries merged by PR
/// number. Live-verified against a repo with 64 @me PRs: GitHub's
/// GraphQL gateway intermittently 502/504s once a query's payload /
/// complexity crosses a threshold (the all-in-one query and even the
/// 17-field core query fail while both halves and the minimal query
/// succeed, flipping minute to minute). Smaller queries stay under
/// the threshold far more reliably; retries in `gh_json` absorb the
/// remaining transient failures. Reviews come from the per-PR
/// GraphQL detail anyway, never from the list payload.
const LIST_FIELDS_A: &str = "number,title,url,author,isDraft,state,updatedAt";
const LIST_FIELDS_B: &str = "number,headRefName,headRefOid,headRepository,headRepositoryOwner,isCrossRepository,maintainerCanModify,baseRefName,mergeable,mergeStateStatus,reviewDecision";
const CHECK_FIELDS: &str = "number,statusCheckRollup";

/// Fields fetched per PR in the detail query (single or batched).
const DETAIL_FIELDS: &str = "headRepository{ viewerPermission } reviews(first:50){ nodes{ id author{ login __typename } authorAssociation state commit{ oid } submittedAt } } reviewThreads(first:100){ nodes{ id isResolved isOutdated path comments(first:1){ nodes{ author{ login } commit{ oid } authorAssociation } } } }";

fn detail_query_single() -> String {
    format!(
        "query($owner:String!,$name:String!,$number:Int!){{ repository(owner:$owner,name:$name){{ pullRequest(number:$number){{ {DETAIL_FIELDS} }}}} }}"
    )
}

/// One GraphQL round-trip for many PRs via aliasing (`p28305:
/// pullRequest(number:28305){...}`). Numbers are u64s, so interpolating
/// them as literals cannot inject anything.
fn detail_query_batch(numbers: &[u64]) -> String {
    let aliases: Vec<String> = numbers
        .iter()
        .map(|n| format!("p{n}:pullRequest(number:{n}){{ {DETAIL_FIELDS} }}"))
        .collect();
    format!(
        "query($owner:String!,$name:String!){{ repository(owner:$owner,name:$name){{ {} }} }}",
        aliases.join(" ")
    )
}

#[derive(Debug, Deserialize, Default)]
struct RawAuthor {
    #[serde(default)]
    login: String,
}
#[derive(Debug, Deserialize)]
struct RawRepo {
    name: String,
}
#[derive(Debug, Deserialize)]
struct RawOwner {
    login: String,
}
#[derive(Debug, Deserialize)]
struct RawReview {
    #[serde(default)]
    id: String,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default, rename = "authorAssociation")]
    author_association: Option<String>,
    state: String,
    #[serde(default)]
    commit: Option<RawCommit>,
    #[serde(default, rename = "submittedAt")]
    submitted_at: Option<String>,
}
#[derive(Debug, Deserialize)]
struct RawCommit {
    oid: String,
}
#[derive(Debug, Deserialize)]
struct RawCheckRollupNode {
    #[serde(rename = "__typename")]
    typename: String,
    // CheckRun fields
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default, rename = "completedAt")]
    completed_at: Option<String>,
    // StatusContext fields
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
}
/// One PR row as returned by any of the split list queries. Every
/// field except `number` is defaulted so each partial query parses;
/// completeness is tracked separately by the caller (a row missing
/// its B-half or checks entry is display-only, never dispatched).
#[derive(Debug, Deserialize, Default)]
struct RawPr {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: RawAuthor,
    #[serde(default, rename = "isDraft")]
    is_draft: bool,
    #[serde(default)]
    state: String,
    #[serde(default, rename = "headRefName")]
    head_ref_name: String,
    #[serde(default, rename = "headRefOid")]
    head_ref_oid: String,
    #[serde(default, rename = "headRepository")]
    head_repository: Option<RawRepo>,
    #[serde(default, rename = "headRepositoryOwner")]
    head_repository_owner: Option<RawOwner>,
    #[serde(default, rename = "isCrossRepository")]
    is_cross_repository: bool,
    #[serde(default, rename = "maintainerCanModify")]
    maintainer_can_modify: bool,
    #[serde(default, rename = "baseRefName")]
    base_ref_name: String,
    #[serde(default)]
    mergeable: String,
    #[serde(rename = "mergeStateStatus", default)]
    merge_state_status: String,
    #[serde(rename = "reviewDecision", default)]
    review_decision: Option<String>,
    #[serde(default)]
    reviews: Vec<RawReview>,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Vec<RawCheckRollupNode>,
    #[serde(rename = "updatedAt", default)]
    updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawChecks {
    number: u64,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Vec<RawCheckRollupNode>,
}

#[derive(Debug, Deserialize)]
struct GqlEnvelope<T> {
    data: Option<T>,
    errors: Option<serde_json::Value>,
}
#[derive(Debug, Deserialize)]
struct GqlRepo {
    repository: Option<GqlPrRepo>,
}
#[derive(Debug, Deserialize)]
struct GqlPrRepo {
    #[serde(rename = "pullRequest")]
    pull_request: Option<GqlPullRequest>,
}
#[derive(Debug, Deserialize)]
struct GqlPullRequest {
    #[serde(rename = "headRepository")]
    head_repository: Option<GqlHeadRepo>,
    #[serde(default)]
    reviews: GqlConnection<GqlReview>,
    #[serde(rename = "reviewThreads", default)]
    review_threads: GqlConnection<GqlThread>,
}
#[derive(Debug, Deserialize)]
struct GqlHeadRepo {
    #[serde(rename = "viewerPermission")]
    viewer_permission: String,
}
#[derive(Debug, Deserialize)]
struct GqlConnection<T> {
    #[serde(default)]
    nodes: Vec<T>,
}
impl<T> Default for GqlConnection<T> {
    fn default() -> Self {
        Self { nodes: Vec::new() }
    }
}
#[derive(Debug, Deserialize, Default)]
struct GqlReview {
    #[serde(default)]
    id: String,
    #[serde(default)]
    author: Option<GqlAuthor>,
    #[serde(default, rename = "authorAssociation")]
    author_association: Option<String>,
    state: String,
    #[serde(default)]
    commit: Option<RawCommit>,
    #[serde(default, rename = "submittedAt")]
    submitted_at: Option<String>,
}
#[derive(Debug, Deserialize)]
struct GqlAuthor {
    login: String,
    #[serde(rename = "__typename", default)]
    typename: Option<String>,
}
#[derive(Debug, Deserialize, Default)]
struct GqlThread {
    id: String,
    #[serde(rename = "isResolved")]
    is_resolved: bool,
    #[serde(rename = "isOutdated")]
    is_outdated: bool,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    comments: GqlConnection<GqlComment>,
}
#[derive(Debug, Deserialize, Default)]
#[allow(dead_code)]
struct GqlComment {
    #[serde(default)]
    author: Option<GqlAuthor>,
    #[serde(default)]
    commit: Option<RawCommit>,
    #[serde(default, rename = "authorAssociation")]
    author_association: Option<String>,
}

pub struct GithubClient {
    runner: Arc<dyn CommandRunner>,
    repo: RepositoryId,
}

/// Stage of a bulk PR fetch, reported to the TUI banner while
/// `fetch_open_prs` runs. Shared behind `Arc<Mutex<_>>` (same pattern
/// as preparation progress) so the draw loop can snapshot it on its
/// 200ms tick without channel-ordering races against `Done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchStage {
    CoreList,
    HeadList,
    Checks,
    Details,
    Merging,
}

#[derive(Debug, Clone)]
pub struct FetchProgress {
    pub stage: FetchStage,
    pub pr_count: Option<usize>,
    pub batches_done: usize,
    pub batches_total: usize,
    pub head_degraded: bool,
    pub checks_degraded: bool,
    pub started_at: Instant,
}

impl FetchProgress {
    pub fn new() -> Self {
        Self {
            stage: FetchStage::CoreList,
            pr_count: None,
            batches_done: 0,
            batches_total: 0,
            head_degraded: false,
            checks_degraded: false,
            started_at: Instant::now(),
        }
    }

    pub fn percent(&self) -> u16 {
        match self.stage {
            FetchStage::CoreList => 10,
            FetchStage::HeadList => 35,
            FetchStage::Checks => 50,
            FetchStage::Details => {
                if self.batches_total == 0 {
                    95
                } else {
                    let frac = self.batches_done.min(self.batches_total) as f64
                        / self.batches_total as f64;
                    (50.0 + 45.0 * frac) as u16
                }
            }
            FetchStage::Merging => 98,
        }
    }

    pub fn label(&self) -> String {
        let mut s = match self.stage {
            FetchStage::CoreList => "Fetching PR list…".to_string(),
            FetchStage::HeadList => "Fetching head/merge info…".to_string(),
            FetchStage::Checks => "Fetching CI checks…".to_string(),
            FetchStage::Details => format!(
                "Fetching review details ({}/{}) batches…",
                self.batches_done, self.batches_total
            ),
            FetchStage::Merging => "Merging PR data…".to_string(),
        };
        if let Some(n) = self.pr_count {
            s.push_str(&format!(" ({n} PRs)"));
        }
        if self.head_degraded {
            s.push_str(" · head info unavailable (display-only)");
        }
        if self.checks_degraded {
            s.push_str(" · checks unavailable (display-only)");
        }
        s
    }

    pub fn elapsed_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

fn update_progress(
    progress: &Option<Arc<Mutex<FetchProgress>>>,
    f: impl FnOnce(&mut FetchProgress),
) {
    if let Some(p) = progress {
        if let Ok(mut g) = p.lock() {
            f(&mut g);
        }
    }
}

/// Transient gateway/network failures worth retrying (spec §14/§15:
/// a failed poll only marks state stale; retrying inside the poll
/// keeps a single 502 from wasting the whole cycle).
fn is_retryable_gateway_error(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("502")
        || t.contains("503")
        || t.contains("504")
        || t.contains("unexpected end of json")
        || t.contains("connection reset")
        || t.contains("timed out")
        || t.contains("rate limit")
}

fn classify_gh_error(stderr: &str, stdout: &str) -> PrloomError {
    let text = format!("{stderr} {stdout}").to_lowercase();
    if text.contains("rate limit") || text.contains("api rate") {
        PrloomError::GitHubRateLimited
    } else if text.contains("401")
        || text.contains("unauthorized")
        || text.contains("auth")
        || text.contains("login")
    {
        PrloomError::GitHubAuthenticationFailed
    } else if text.contains("could not resolve")
        || text.contains("network")
        || text.contains("dial tcp")
        || text.contains("timeout")
    {
        PrloomError::GitHubFetchFailed("network error".into())
    } else {
        PrloomError::GitHubFetchFailed(stderr.trim().to_string())
    }
}

fn parse_ts(s: &Option<String>) -> Option<DateTime<Utc>> {
    s.as_ref().and_then(|v| {
        DateTime::parse_from_rfc3339(v)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    })
}

impl GithubClient {
    pub fn new(runner: Arc<dyn CommandRunner>, repo: RepositoryId) -> Self {
        Self { runner, repo }
    }

    pub async fn me(&self) -> Result<String> {
        let out = self
            .runner
            .execute(&CommandSpec::new("gh", vec!["api".into(), "user".into()]).with_timeout(30))
            .await
            .map_err(|_| PrloomError::GitHubCliNotInstalled)?;
        if !out.success() {
            return Err(classify_gh_error(&out.stderr, &out.stdout));
        }
        let v: serde_json::Value = serde_json::from_str(&out.stdout)
            .map_err(|e| PrloomError::InvalidGitHubResponse(e.to_string()))?;
        v.get("login")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| PrloomError::InvalidGitHubResponse("missing login".into()))
    }

    /// Ask GitHub to merge the PR's base branch HEAD into its head
    /// branch server-side (#17: the TUI equivalent of GitHub's
    /// "Update branch" button). `expected_head_sha` makes the call
    /// optimistic-concurrency safe: if the head moved since the
    /// snapshot was fetched, GitHub rejects with 422 instead of
    /// updating a PR the user is no longer looking at. No local
    /// worktree/git path is involved, and nothing is ever written to
    /// the base branch or force-pushed.
    ///
    /// Deliberately a single attempt, not `gh_json`: the gateway
    /// retry loop is for idempotent reads, and re-sending this
    /// mutating PUT with a now-stale `expected_head_sha` after a
    /// lost response would only manufacture a confusing 422. The
    /// 202 accept body may be empty, so no JSON is parsed here.
    pub async fn update_pr_branch(&self, number: u64, expected_head_sha: &str) -> Result<()> {
        let args = vec![
            "api".into(),
            "-X".into(),
            "PUT".into(),
            format!("repos/{}/pulls/{number}/update-branch", self.repo.full()),
            "-f".into(),
            format!("expected_head_sha={expected_head_sha}"),
        ];
        let out = self
            .runner
            .execute(&CommandSpec::new("gh", args).with_timeout(60))
            .await?;
        if out.success() {
            return Ok(());
        }
        Err(classify_gh_error(&out.stderr, &out.stdout))
    }

    async fn gh_json<T: for<'de> Deserialize<'de>>(&self, args: Vec<String>) -> Result<T> {
        // GitHub's GraphQL gateway intermittently returns 502/503/504
        // or truncated bodies for larger queries (live-measured on a
        // 64-PR repo: the same query alternates success/502 within
        // minutes). Retry transient gateway failures with backoff
        // before giving up; auth/parse errors are not retried.
        let mut last_err: Option<PrloomError> = None;
        for attempt in 0..3u32 {
            let out = match self
                .runner
                .execute(&CommandSpec::new("gh", args.clone()).with_timeout(60))
                .await
            {
                Ok(o) => o,
                Err(e) => return Err(e),
            };
            if out.success() {
                return serde_json::from_str(&out.stdout).map_err(|e| {
                    PrloomError::InvalidGitHubResponse(format!(
                        "{e}: {}",
                        out.stdout.chars().take(300).collect::<String>()
                    ))
                });
            }
            let text = format!("{} {}", out.stderr, out.stdout);
            last_err = Some(classify_gh_error(&out.stderr, &out.stdout));
            if !is_retryable_gateway_error(&text) || attempt == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1u64 + attempt as u64 * 3)).await;
        }
        Err(last_err.unwrap_or_else(|| PrloomError::GitHubFetchFailed("unknown gh error".into())))
    }

    /// All open PRs authored by @me in the configured repository.
    /// Two lighter list queries (core + checks) merged by number, then
    /// per-PR GraphQL details fetched concurrently.
    pub async fn fetch_open_prs(
        &self,
        progress: Option<Arc<Mutex<FetchProgress>>>,
    ) -> Result<Vec<PullRequestSnapshot>> {
        let list_args = |fields: &str| {
            vec![
                "pr".into(),
                "list".into(),
                "--repo".into(),
                self.repo.full(),
                "--author".into(),
                "@me".into(),
                "--state".into(),
                "open".into(),
                "--limit".into(),
                "200".into(),
                "--json".into(),
                fields.into(),
            ]
        };
        // Query A (identity/display fields) is required: without the
        // PR list itself there is nothing honest to show.
        let mut raws: Vec<RawPr> = self.gh_json(list_args(LIST_FIELDS_A)).await?;
        let pr_count = raws.len();
        update_progress(&progress, |p| {
            p.stage = FetchStage::HeadList;
            p.pr_count = Some(pr_count);
        });
        // Queries B (head/merge/review) and checks degrade, don't fail
        // the whole poll: a gateway 502 on either still leaves a usable
        // display snapshot, but rows missing those parts are marked
        // display-only (details_ok=false, never dispatched) and the
        // next poll retries. A wrong "no CI failures / mergeable"
        // conclusion must never be drawn from missing data.
        let (b_rows, b_ok) = match self.gh_json::<Vec<RawPr>>(list_args(LIST_FIELDS_B)).await {
            Ok(r) => (r, true),
            Err(e) => {
                tracing::warn!(
                    "head/merge list fetch failed, degrading to display-only snapshots: {e}"
                );
                (Vec::new(), false)
            }
        };
        update_progress(&progress, |p| {
            p.stage = FetchStage::Checks;
            p.head_degraded = !b_ok;
        });
        let (checks, checks_ok) = match self
            .gh_json::<Vec<RawChecks>>(list_args(CHECK_FIELDS))
            .await
        {
            Ok(c) => (c, true),
            Err(e) => {
                tracing::warn!(
                    "checks rollup fetch failed, degrading to display-only snapshots: {e}"
                );
                (Vec::new(), false)
            }
        };
        let mut b_by_number: std::collections::HashMap<u64, RawPr> =
            b_rows.into_iter().map(|r| (r.number, r)).collect();
        let b_numbers: std::collections::HashSet<u64> = b_by_number.keys().copied().collect();
        let mut checks_by_number: std::collections::HashMap<u64, Vec<RawCheckRollupNode>> = checks
            .into_iter()
            .map(|c| (c.number, c.status_check_rollup))
            .collect();
        let check_numbers: std::collections::HashSet<u64> =
            checks_by_number.keys().copied().collect();
        for raw in &mut raws {
            if let Some(b) = b_by_number.remove(&raw.number) {
                raw.head_ref_name = b.head_ref_name;
                raw.head_ref_oid = b.head_ref_oid;
                raw.head_repository = b.head_repository;
                raw.head_repository_owner = b.head_repository_owner;
                raw.is_cross_repository = b.is_cross_repository;
                raw.maintainer_can_modify = b.maintainer_can_modify;
                raw.base_ref_name = b.base_ref_name;
                raw.mergeable = b.mergeable;
                raw.merge_state_status = b.merge_state_status;
                raw.review_decision = b.review_decision;
            }
            if let Some(rollup) = checks_by_number.remove(&raw.number) {
                raw.status_check_rollup = rollup;
            }
        }
        // Batched detail fetch: chunks of 8 PRs per GraphQL round-trip
        // (alias per PR), chunks fetched concurrently. This replaces
        // one request per PR — far fewer gateway round-trips, and each
        // batch stays well under the gateway's payload threshold.
        let numbers: Vec<u64> = raws.iter().map(|r| r.number).collect();
        let batches_total = numbers.chunks(8).count();
        update_progress(&progress, |p| {
            p.stage = FetchStage::Details;
            p.checks_degraded = !checks_ok;
            p.batches_total = batches_total;
            p.batches_done = 0;
        });
        let mut detail_set = tokio::task::JoinSet::new();
        for chunk in numbers.chunks(8) {
            let chunk: Vec<u64> = chunk.to_vec();
            let client = GithubClient::new(self.runner.clone(), self.repo.clone());
            detail_set.spawn(async move { client.fetch_details_batch(&chunk).await });
        }
        let mut details: std::collections::HashMap<u64, std::result::Result<PrDetails, ()>> =
            std::collections::HashMap::new();
        while let Some(res) = detail_set.join_next().await {
            if let Ok(map) = res {
                details.extend(map);
            }
            update_progress(&progress, |p| {
                p.batches_done = p.batches_done.saturating_add(1);
            });
        }
        update_progress(&progress, |p| {
            p.stage = FetchStage::Merging;
        });
        let fetched_at = Utc::now();
        let mut out = Vec::with_capacity(raws.len());
        for raw in raws {
            let detail = details.remove(&raw.number);
            let list_complete = b_ok
                && checks_ok
                && b_numbers.contains(&raw.number)
                && check_numbers.contains(&raw.number);
            out.push(self.enrich(raw, fetched_at, detail, list_complete));
        }
        Ok(out)
    }

    /// One PR by number (used for queue revalidation and post-worker checks).
    pub async fn fetch_pr(&self, number: u64) -> Result<PullRequestSnapshot> {
        let raws: Vec<RawPr> = self
            .gh_json(vec![
                "pr".into(),
                "list".into(),
                "--repo".into(),
                self.repo.full(),
                "--state".into(),
                "all".into(),
                "--search".into(),
                format!("{number} in:number"),
                "--limit".into(),
                "5".into(),
                "--json".into(),
                LIST_FIELDS.into(),
            ])
            .await?;
        let raw = raws
            .into_iter()
            .find(|r| r.number == number)
            .ok_or_else(|| PrloomError::GitHubFetchFailed(format!("PR #{number} not found")))?;
        let detail = Some(self.fetch_details(number).await.map_err(|_| ()));
        Ok(self.enrich(raw, Utc::now(), detail, true))
    }

    fn enrich(
        &self,
        raw: RawPr,
        fetched_at: DateTime<Utc>,
        detail: Option<std::result::Result<PrDetails, ()>>,
        checks_ok: bool,
    ) -> PullRequestSnapshot {
        let head_owner = raw.head_repository_owner.as_ref().map(|o| o.login.clone());
        let head_repo = raw.head_repository.as_ref().map(|r| r.name.clone());
        let mut checks = Vec::new();
        for node in &raw.status_check_rollup {
            match node.typename.as_str() {
                "CheckRun" => {
                    let status = CheckStatus::from_gh_check_run(node.status.as_deref());
                    let conclusion = Conclusion::from_gh(node.conclusion.as_deref().unwrap_or(""));
                    // Preserve the raw string only for unrecognised
                    // values (unknown status, or a completed check with
                    // an unknown/missing conclusion) so Details can name
                    // it and the app can log it once per distinct value.
                    let raw_state = if status == CheckStatus::Unknown {
                        Some(node.status.clone().unwrap_or_default())
                    } else if status == CheckStatus::Completed && conclusion == Conclusion::Unknown
                    {
                        Some(node.conclusion.clone().unwrap_or_default())
                    } else {
                        None
                    };
                    checks.push(Check {
                        name: node.name.clone().unwrap_or_default(),
                        status,
                        conclusion,
                        head_sha: raw.head_ref_oid.clone(),
                        completed_at: parse_ts(&node.completed_at),
                        raw_state,
                    });
                }
                "StatusContext" => {
                    let (status, conclusion) =
                        CheckStatus::from_gh_status_context(node.state.as_deref());
                    let raw_state = if status == CheckStatus::Unknown {
                        Some(node.state.clone().unwrap_or_default())
                    } else {
                        None
                    };
                    checks.push(Check {
                        name: node.context.clone().unwrap_or_default(),
                        status,
                        conclusion,
                        head_sha: raw.head_ref_oid.clone(),
                        completed_at: parse_ts(&node.created_at),
                        raw_state,
                    });
                }
                _ => {}
            }
        }
        let reviews_from_list: Vec<ReviewInfo> = raw
            .reviews
            .iter()
            .map(|r| ReviewInfo {
                id: r.id.clone(),
                author: r
                    .author
                    .as_ref()
                    .map(|a| a.login.clone())
                    .unwrap_or_default(),
                author_type: r.author_association.clone().unwrap_or_default(),
                state: r.state.clone(),
                commit_id: r.commit.as_ref().map(|c| c.oid.clone()).unwrap_or_default(),
                submitted_at: parse_ts(&r.submitted_at),
            })
            .collect();

        let mut details_ok = checks_ok;
        let mut threads: Vec<ReviewThreadInfo> = Vec::new();
        let mut reviews = reviews_from_list;
        let mut head_can_push = false;
        if head_owner.is_some() && head_repo.is_some() {
            match detail {
                Some(Ok(detail)) => {
                    threads = detail.threads;
                    for t in &mut threads {
                        t.is_author_comment = t.author == raw.author.login;
                    }
                    if !detail.reviews.is_empty() {
                        reviews = detail.reviews;
                    }
                    head_can_push = detail.can_push;
                }
                _ => {
                    details_ok = false;
                }
            }
        } else {
            details_ok = false;
        }
        // Fallback only when detail fetch failed but this is our own repo
        // and gh says maintainers can modify: still not trusted for
        // dispatch because details_ok stays false.
        let _ = raw.maintainer_can_modify;
        let _ = raw.is_cross_repository;

        PullRequestSnapshot {
            number: raw.number,
            title: raw.title,
            url: raw.url,
            author: raw.author.login,
            is_draft: raw.is_draft,
            state: match raw.state.as_str() {
                "CLOSED" => PrState::Closed,
                "MERGED" => PrState::Merged,
                _ => PrState::Open,
            },
            head_sha: raw.head_ref_oid,
            head_ref: raw.head_ref_name,
            head_owner,
            head_repo,
            head_can_push,
            base_ref: raw.base_ref_name,
            mergeable: Mergeable::from_gh(&raw.mergeable),
            merge_state_status: raw.merge_state_status,
            review_decision: ReviewDecision::from_gh(raw.review_decision.as_deref()),
            checks,
            reviews,
            threads,
            updated_at: parse_ts(&raw.updated_at),
            fetched_at,
            details_ok,
        }
    }

    async fn fetch_details(&self, number: u64) -> Result<PrDetails> {
        let env: GqlEnvelope<GqlRepo> = self
            .gh_json(vec![
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={}", detail_query_single()),
                "-F".into(),
                format!("owner={}", self.repo.owner),
                "-F".into(),
                format!("name={}", self.repo.name),
                "-F".into(),
                format!("number={number}"),
            ])
            .await?;
        if let Some(errors) = env.errors {
            return Err(PrloomError::InvalidGitHubResponse(format!(
                "graphql: {errors}"
            )));
        }
        let pr = env
            .data
            .and_then(|d| d.repository)
            .and_then(|r| r.pull_request)
            .ok_or_else(|| PrloomError::InvalidGitHubResponse("missing pullRequest".into()))?;
        Ok(pr_details_from_gql(pr))
    }

    /// Batched detail fetch: one GraphQL round-trip for a chunk of PRs
    /// (alias per PR). Missing/unparseable aliases become per-PR errors
    /// so one bad entry never poisons the batch.
    async fn fetch_details_batch(
        &self,
        numbers: &[u64],
    ) -> std::collections::HashMap<u64, std::result::Result<PrDetails, ()>> {
        let mut out: std::collections::HashMap<u64, std::result::Result<PrDetails, ()>> =
            std::collections::HashMap::new();
        if numbers.is_empty() {
            return out;
        }
        let value: std::result::Result<serde_json::Value, PrloomError> = self
            .gh_json(vec![
                "api".into(),
                "graphql".into(),
                "-f".into(),
                format!("query={}", detail_query_batch(numbers)),
                "-F".into(),
                format!("owner={}", self.repo.owner),
                "-F".into(),
                format!("name={}", self.repo.name),
            ])
            .await;
        let value = match value {
            Ok(v) => v,
            Err(_) => {
                for n in numbers {
                    out.insert(*n, Err(()));
                }
                return out;
            }
        };
        let repo = value.get("data").and_then(|d| d.get("repository"));
        for n in numbers {
            let mapped = repo
                .and_then(|r| r.get(format!("p{n}")))
                .and_then(|node| serde_json::from_value::<GqlPullRequest>(node.clone()).ok())
                .map(pr_details_from_gql);
            out.insert(*n, mapped.ok_or(()));
        }
        out
    }
}

fn pr_details_from_gql(pr: GqlPullRequest) -> PrDetails {
    let can_push = pr
        .head_repository
        .as_ref()
        .map(|h| matches!(h.viewer_permission.as_str(), "WRITE" | "ADMIN" | "MAINTAIN"))
        .unwrap_or(false);
    let reviews = pr
        .reviews
        .nodes
        .iter()
        .map(|r| ReviewInfo {
            id: r.id.clone(),
            author: r
                .author
                .as_ref()
                .map(|a| a.login.clone())
                .unwrap_or_default(),
            author_type: r
                .author
                .as_ref()
                .and_then(|a| a.typename.clone())
                .or_else(|| r.author_association.clone())
                .unwrap_or_default(),
            state: r.state.clone(),
            commit_id: r.commit.as_ref().map(|c| c.oid.clone()).unwrap_or_default(),
            submitted_at: parse_ts(&r.submitted_at),
        })
        .collect();
    let threads = pr
        .review_threads
        .nodes
        .iter()
        .map(|t| {
            let first = t.comments.nodes.first();
            let author = first
                .and_then(|c| c.author.as_ref())
                .map(|a| a.login.clone())
                .unwrap_or_default();
            ReviewThreadInfo {
                id: t.id.clone(),
                author: author.clone(),
                is_resolved: t.is_resolved,
                is_outdated: t.is_outdated,
                is_author_comment: false, // filled by caller via author==pr.author check in domain
                associated_sha: first.and_then(|c| c.commit.as_ref()).map(|c| c.oid.clone()),
                path: t.path.clone(),
            }
        })
        .collect();
    PrDetails {
        can_push,
        reviews,
        threads,
    }
}

pub struct PrDetails {
    pub can_push: bool,
    pub reviews: Vec<ReviewInfo>,
    pub threads: Vec<ReviewThreadInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_list_payload() {
        let json = r#"[{
          "number": 7, "title": "T", "url": "u", "author": {"login":"me"},
          "isDraft": false, "state": "OPEN", "headRefName": "f", "headRefOid": "abc",
          "headRepository": {"name":"repo"}, "headRepositoryOwner": {"login":"me"},
          "isCrossRepository": false, "maintainerCanModify": true, "baseRefName": "main",
          "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN", "reviewDecision": null,
          "reviews": [], "statusCheckRollup": [
            {"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"FAILURE","completedAt":"2026-01-01T00:00:00Z"},
            {"__typename":"StatusContext","context":"legacy","state":"SUCCESS","createdAt":"2026-01-01T00:00:00Z"}
          ], "updatedAt": "2026-01-01T00:00:00Z"
        }]"#;
        let raws: Vec<RawPr> = serde_json::from_str(json).unwrap();
        assert_eq!(raws[0].status_check_rollup.len(), 2);
        assert_eq!(
            raws[0].status_check_rollup[0].conclusion.as_deref(),
            Some("FAILURE")
        );
    }

    #[test]
    fn enrich_classifies_every_checkrun_and_statuscontext_state() {
        use crate::command::fake::FakeRunner;
        let nodes = [
            r#"{"__typename":"CheckRun","name":"queued","status":"QUEUED"}"#,
            r#"{"__typename":"CheckRun","name":"inprog","status":"IN_PROGRESS"}"#,
            r#"{"__typename":"CheckRun","name":"requested","status":"REQUESTED"}"#,
            r#"{"__typename":"CheckRun","name":"waiting","status":"WAITING"}"#,
            r#"{"__typename":"CheckRun","name":"pending","status":"PENDING"}"#,
            r#"{"__typename":"CheckRun","name":"ok","status":"COMPLETED","conclusion":"SUCCESS"}"#,
            r#"{"__typename":"CheckRun","name":"skip","status":"COMPLETED","conclusion":"SKIPPED"}"#,
            r#"{"__typename":"CheckRun","name":"neutral","status":"COMPLETED","conclusion":"NEUTRAL"}"#,
            r#"{"__typename":"CheckRun","name":"fail","status":"COMPLETED","conclusion":"FAILURE"}"#,
            r#"{"__typename":"CheckRun","name":"timeout","status":"COMPLETED","conclusion":"TIMED_OUT"}"#,
            r#"{"__typename":"CheckRun","name":"startup","status":"COMPLETED","conclusion":"STARTUP_FAILURE"}"#,
            r#"{"__typename":"CheckRun","name":"action","status":"COMPLETED","conclusion":"ACTION_REQUIRED"}"#,
            r#"{"__typename":"CheckRun","name":"cancelled","status":"COMPLETED","conclusion":"CANCELLED"}"#,
            r#"{"__typename":"CheckRun","name":"stale","status":"COMPLETED","conclusion":"STALE"}"#,
            r#"{"__typename":"CheckRun","name":"futureconc","status":"COMPLETED","conclusion":"FUTURE_X"}"#,
            r#"{"__typename":"CheckRun","name":"noconc","status":"COMPLETED"}"#,
            r#"{"__typename":"CheckRun","name":"futurestatus","status":"FUTURE_STATUS"}"#,
            r#"{"__typename":"StatusContext","context":"ctx-ok","state":"SUCCESS"}"#,
            r#"{"__typename":"StatusContext","context":"ctx-fail","state":"FAILURE"}"#,
            r#"{"__typename":"StatusContext","context":"ctx-err","state":"ERROR"}"#,
            r#"{"__typename":"StatusContext","context":"ctx-pend","state":"PENDING"}"#,
            r#"{"__typename":"StatusContext","context":"ctx-exp","state":"EXPECTED"}"#,
            r#"{"__typename":"StatusContext","context":"ctx-future","state":"FUTURE_STATE"}"#,
            r#"{"__typename":"SomethingElse","name":"ignored"}"#,
        ];
        let json = format!(
            r#"{{"number":7,"title":"T","url":"u","author":{{"login":"me"}},
              "isDraft":false,"state":"OPEN","headRefName":"f","headRefOid":"abc",
              "headRepository":{{"name":"repo"}},"headRepositoryOwner":{{"login":"me"}},
              "isCrossRepository":false,"maintainerCanModify":true,"baseRefName":"main",
              "mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","reviewDecision":null,
              "reviews":[],"statusCheckRollup":[{}],"updatedAt":"2026-01-01T00:00:00Z"}}"#,
            nodes.join(",")
        );
        let raw: RawPr = serde_json::from_str(&json).unwrap();
        let client = GithubClient::new(
            Arc::new(FakeRunner::new()),
            RepositoryId::new("github.com", "me", "repo"),
        );
        // detail=None only affects details_ok, never the checks.
        let pr = client.enrich(raw, Utc::now(), None, true);
        let by_name = |n: &str| {
            pr.checks.iter().find(|c| c.name == n).unwrap_or_else(|| {
                panic!(
                    "check {n} missing from {:?}",
                    pr.checks.iter().map(|c| &c.name).collect::<Vec<_>>()
                )
            })
        };
        for (name, status, conclusion, raw_state, class) in [
            (
                "queued",
                CheckStatus::Queued,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "inprog",
                CheckStatus::InProgress,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "requested",
                CheckStatus::Requested,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "waiting",
                CheckStatus::Waiting,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "pending",
                CheckStatus::Pending,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "ok",
                CheckStatus::Completed,
                Conclusion::Success,
                None,
                CheckClass::Passing,
            ),
            (
                "skip",
                CheckStatus::Completed,
                Conclusion::Skipped,
                None,
                CheckClass::Passing,
            ),
            (
                "neutral",
                CheckStatus::Completed,
                Conclusion::Neutral,
                None,
                CheckClass::Passing,
            ),
            (
                "fail",
                CheckStatus::Completed,
                Conclusion::Failure,
                None,
                CheckClass::Failing,
            ),
            (
                "timeout",
                CheckStatus::Completed,
                Conclusion::TimedOut,
                None,
                CheckClass::Failing,
            ),
            (
                "startup",
                CheckStatus::Completed,
                Conclusion::StartupFailure,
                None,
                CheckClass::Failing,
            ),
            (
                "action",
                CheckStatus::Completed,
                Conclusion::ActionRequired,
                None,
                CheckClass::UnusualTerminal,
            ),
            (
                "cancelled",
                CheckStatus::Completed,
                Conclusion::Cancelled,
                None,
                CheckClass::UnusualTerminal,
            ),
            (
                "stale",
                CheckStatus::Completed,
                Conclusion::Stale,
                None,
                CheckClass::UnusualTerminal,
            ),
            (
                "futureconc",
                CheckStatus::Completed,
                Conclusion::Unknown,
                Some("FUTURE_X"),
                CheckClass::UnusualTerminal,
            ),
            (
                "noconc",
                CheckStatus::Completed,
                Conclusion::Unknown,
                Some(""),
                CheckClass::UnusualTerminal,
            ),
            (
                "futurestatus",
                CheckStatus::Unknown,
                Conclusion::Unknown,
                Some("FUTURE_STATUS"),
                CheckClass::UnusualTerminal,
            ),
            (
                "ctx-ok",
                CheckStatus::Completed,
                Conclusion::Success,
                None,
                CheckClass::Passing,
            ),
            (
                "ctx-fail",
                CheckStatus::Completed,
                Conclusion::Failure,
                None,
                CheckClass::Failing,
            ),
            (
                "ctx-err",
                CheckStatus::Completed,
                Conclusion::Failure,
                None,
                CheckClass::Failing,
            ),
            (
                "ctx-pend",
                CheckStatus::Pending,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "ctx-exp",
                CheckStatus::Expected,
                Conclusion::Unknown,
                None,
                CheckClass::Pending,
            ),
            (
                "ctx-future",
                CheckStatus::Unknown,
                Conclusion::Unknown,
                Some("FUTURE_STATE"),
                CheckClass::UnusualTerminal,
            ),
        ] {
            let c = by_name(name);
            assert_eq!(
                (
                    c.status,
                    c.conclusion,
                    c.raw_state.as_deref(),
                    c.classification()
                ),
                (status, conclusion, raw_state, class),
                "check {name}"
            );
        }
        // Unknown __typename nodes stay ignored; pending words survive.
        assert!(pr.checks.iter().all(|c| c.name != "ignored"));
        assert_eq!(by_name("waiting").state_word(), "waiting");
        assert_eq!(by_name("ctx-exp").state_word(), "expected");
        assert_eq!(by_name("futureconc").state_word(), "unknown: FUTURE_X");
        assert_eq!(by_name("action").state_word(), "action_required");
    }

    #[test]
    fn batch_query_uses_alias_per_pr() {
        let q = detail_query_batch(&[28305, 28052]);
        assert!(q.contains("p28305:pullRequest(number:28305)"), "{q}");
        assert!(q.contains("p28052:pullRequest(number:28052)"), "{q}");
        assert!(q.contains("reviewThreads(first:100)"), "{q}");
        assert!(detail_query_single().contains("$number:Int!"));
    }

    #[test]
    fn maps_gql_pull_request_to_details() {
        let v: serde_json::Value = serde_json::json!({
            "headRepository": {"viewerPermission": "ADMIN"},
            "reviews": {"nodes": [
                {"id": "r1", "author": {"login": "rev", "__typename": "User"},
                 "authorAssociation": "CONTRIBUTOR", "state": "CHANGES_REQUESTED",
                 "commit": {"oid": "abc123"}, "submittedAt": "2026-01-01T00:00:00Z"}
            ]},
            "reviewThreads": {"nodes": [
                {"id": "t1", "isResolved": false, "isOutdated": false, "path": "src/a.rs",
                 "comments": {"nodes": [
                     {"author": {"login": "rev"}, "commit": {"oid": "abc123"}, "authorAssociation": "CONTRIBUTOR"}
                 ]}}
            ]}
        });
        let pr: GqlPullRequest = serde_json::from_value(v).unwrap();
        let d = pr_details_from_gql(pr);
        assert!(d.can_push);
        assert_eq!(d.reviews.len(), 1);
        assert_eq!(d.reviews[0].commit_id, "abc123");
        assert_eq!(d.threads.len(), 1);
        assert_eq!(d.threads[0].associated_sha.as_deref(), Some("abc123"));
        assert_eq!(d.threads[0].author, "rev");
    }

    #[test]
    fn retryable_gateway_errors() {
        assert!(is_retryable_gateway_error("HTTP 502: 502 Bad Gateway"));
        assert!(is_retryable_gateway_error("HTTP 504: 504 Gateway Timeout"));
        assert!(is_retryable_gateway_error("unexpected end of JSON input"));
        assert!(is_retryable_gateway_error("API rate limit exceeded"));
        assert!(!is_retryable_gateway_error("HTTP 401 Bad credentials"));
        assert!(!is_retryable_gateway_error("not found"));
    }

    #[test]
    fn fetch_progress_percent_and_label() {
        let mut p = FetchProgress::new();
        assert_eq!(p.percent(), 10);
        p.stage = FetchStage::HeadList;
        p.pr_count = Some(64);
        assert_eq!(p.percent(), 35);
        assert!(p.label().contains("64 PRs"), "{}", p.label());
        p.stage = FetchStage::Details;
        p.batches_total = 8;
        p.batches_done = 4;
        assert_eq!(p.percent(), 72);
        assert!(p.label().contains("4/8"), "{}", p.label());
        // Zero batches (no PRs) must not divide by zero / get stuck low.
        p.batches_total = 0;
        p.batches_done = 0;
        assert_eq!(p.percent(), 95);
        p.stage = FetchStage::Merging;
        assert_eq!(p.percent(), 98);
        p.head_degraded = true;
        assert!(p.label().contains("display-only"), "{}", p.label());
    }

    #[test]
    fn error_classification() {
        assert!(matches!(
            classify_gh_error("API rate limit exceeded", ""),
            PrloomError::GitHubRateLimited
        ));
        assert!(matches!(
            classify_gh_error("HTTP 401 Bad credentials", ""),
            PrloomError::GitHubAuthenticationFailed
        ));
    }

    fn update_branch_client(runner: Arc<crate::command::fake::FakeRunner>) -> GithubClient {
        GithubClient::new(runner, RepositoryId::new("github.com", "me", "repo"))
    }

    #[tokio::test]
    async fn update_pr_branch_pins_put_endpoint_and_expected_sha() {
        use crate::command::fake::FakeRunner;
        use crate::command::CommandOutput;
        let runner = Arc::new(FakeRunner::new());
        // 202 accepts may carry an empty body; success must not
        // depend on parsing any JSON back.
        runner.on(
            "gh",
            CommandOutput {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            },
        );
        let client = update_branch_client(runner.clone());
        client
            .update_pr_branch(42, "aaa111bbb222")
            .await
            .expect("exit-0 update-branch must succeed");
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "exactly one request per activation");
        assert_eq!(calls[0].program, "gh");
        assert_eq!(
            calls[0].args,
            vec![
                "api".to_string(),
                "-X".to_string(),
                "PUT".to_string(),
                "repos/me/repo/pulls/42/update-branch".to_string(),
                "-f".to_string(),
                "expected_head_sha=aaa111bbb222".to_string(),
            ],
            "endpoint, method and expected-sha payload are pinned"
        );
        assert_eq!(calls[0].timeout_secs, 60);
    }

    #[tokio::test]
    async fn update_pr_branch_failure_surfaces_gh_message_without_retry() {
        use crate::command::fake::FakeRunner;
        use crate::command::CommandOutput;
        // 422 (head moved / conflict / already up to date) and 403
        // (missing permission) keep GitHub's message; even a
        // retryable-looking 502 is sent exactly once because this
        // PUT mutates (see `update_pr_branch` docs).
        for (stderr, needle) in [
            ("gh: Head branch is out of sync (HTTP 422)", "422"),
            ("gh: Resource not accessible (HTTP 403)", "403"),
            ("HTTP 502: 502 Bad Gateway", "502"),
        ] {
            let runner = Arc::new(FakeRunner::new());
            runner.on(
                "gh",
                CommandOutput {
                    code: Some(1),
                    stdout: String::new(),
                    stderr: stderr.to_string(),
                },
            );
            let client = update_branch_client(runner.clone());
            let err = client
                .update_pr_branch(42, "aaa111")
                .await
                .expect_err("non-zero gh exit must fail the update");
            assert!(
                err.to_string().contains(needle),
                "error should carry GitHub's message ({needle}): {err}"
            );
            assert_eq!(
                runner.calls.lock().unwrap().len(),
                1,
                "mutating PUT must not be retried ({stderr})"
            );
        }
    }
}
