/// What every sync phase works with.
struct Shared<'a, 'c> {
    client: &'a GitHubClient,
    store: RefCell<&'a mut Store>,
    report: RefCell<SyncReport>,
    subject: &'a Subject,
    opts: &'a SyncOptions,
    progress: &'a dyn Fn(SyncProgress),
    /// Pending confirmation of `subject` (see [`run`]). Its own lifetime,
    /// as `ViewerCheck` is invariant in it.
    check: Option<ViewerCheck<'c>>,
    /// The sync record, created by the first write.
    run_id: &'a Cell<Option<i64>>,
}

impl Shared<'_, '_> {
    /// Waits until the sync may write to the store: `subject` is
    /// confirmed and the sync record exists. Every write goes through here.
    async fn writable(&self) -> Result<()> {
        if !confirmed(self.check.as_ref(), self.subject).await {
            return Err(AppError::Other(UNCONFIRMED.into()));
        }
        if self.run_id.get().is_none() {
            let id = self.store.borrow_mut().begin_sync_run(
                &self.subject.login,
                Some(self.opts.period),
                self.opts.now,
            )?;
            self.run_id.set(Some(id));
        }
        Ok(())
    }
}

type SearchStatus = Vec<(Period, CoverageStatus, Option<String>)>;

/// Pull requests to fetch, in groups as they are found.
type PrQueue = futures::channel::mpsc::UnboundedSender<Vec<PrKey>>;

/// Finds pull requests updated in `ranges` and queues the ones to fetch.
/// Each range is searched from its start with no upper bound: GitHub
/// matches `updated:` against the current update time, so a pull request
/// active in a range but updated again later, even during this sync, is
/// only found that way. The range is still what is recorded as covered.
/// Changed ones are queued as soon as the search that found them returns,
/// and those found by `involves:` as soon as their search page arrives, so
/// fetching them does not wait for the remaining searches or pages (one of
/// which may wait for a rate limit). Once every search is done, the repositories
/// found are sent to `pr_repos`, and pull requests whose last found version
/// is changed but was not queued yet, and stale open ones, are queued.
async fn search_prs(
    sh: &Shared<'_, '_>,
    ranges: &[Period],
    states: &HashMap<String, (Option<Timestamp>, CoverageStatus)>,
    stale_open: Vec<(String, PrKey)>,
    pr_repos: tokio::sync::oneshot::Sender<Vec<RepositoryRef>>,
    queue: PrQueue,
    queued: &Cell<usize>,
) -> Result<SearchStatus> {
    let (client, subject, opts) = (sh.client, sh.subject, sh.opts);
    let unchanged = |r: &IssueRef| {
        !opts.full
            && matches!(
                states.get(&r.node_id),
                Some((Some(u), CoverageStatus::Complete)) if *u == r.updated_at
            )
    };
    let key = |r: &IssueRef| (RepositoryRef::new(r.owner.clone(), r.name.clone()), r.number);
    let send = |keys: Vec<PrKey>| {
        if !keys.is_empty() {
            queued.set(queued.get() + keys.len());
            // The receiver is only gone when fetching failed, which fails
            // the sync anyway.
            drop(queue.unbounded_send(keys));
        }
    };
    let seen: RefCell<HashSet<String>> = RefCell::default();
    // Queues the pull requests of `found` that are changed and not queued
    // yet.
    let queue_changed = |found: &[IssueRef]| {
        let keys = found
            .iter()
            .filter(|r| !unchanged(r) && seen.borrow_mut().insert(r.node_id.clone()))
            .map(key)
            .collect();
        send(keys);
    };
    let mut refs: BTreeMap<String, IssueRef> = BTreeMap::new();
    let mut search_status = Vec::new();
    for range in ranges {
        (sh.progress)(SyncProgress::Searching(DataKind::PullRequests));
        let mut statuses = Vec::new();
        let mut reasons = Vec::new();
        let detail = |q: &str| {
            (sh.progress)(SyncProgress::Detail(format!(
                "searching pull requests: {q} updated since {}",
                range.start.strftime("%Y-%m-%d")
            )));
        };
        let search = |q: String| async move {
            detail(&q);
            client
                .search_issues(&q, IssueKind::PullRequest, range.start, opts.public_only)
                .await
        };
        let mut take = |found: Fetched<Vec<IssueRef>>| {
            statuses.push(found.status);
            reasons.extend(found.reason);
            queue_changed(&found.items);
            for r in found.items {
                refs.insert(r.node_id.clone(), r);
            }
            // Kept up to date, so that it is right even if a later search
            // fails.
            sh.report.borrow_mut().pull_requests_found = refs.len() as u64;
        };
        // The searches start together, in the order the client sends them
        // when they wait for their turn. Merged pull requests in owned
        // repositories are searched too; which of them are new is only
        // known once the other searches are done.
        let involves = async {
            let q = format!("involves:{}", subject.login);
            detail(&q);
            let found = client
                .search_issues_by_page(
                    &q,
                    IssueKind::PullRequest,
                    range.start,
                    opts.public_only,
                    queue_changed,
                )
                .await?;
            take(found);
            Ok::<_, AppError>(())
        };
        let reviewed = search(format!("reviewed-by:{}", subject.login));
        let owned_search = search_merged_in_owned_repos(sh, *range);
        let (involves, reviewed, owned) = futures::join!(involves, reviewed, owned_search);
        involves?;
        take(reviewed?);
        let merged = merged_by_subject(sh, owned?, &refs, &unchanged).await?;
        statuses.push(merged.status);
        reasons.extend(merged.reason);
        queue_changed(&merged.items);
        for r in merged.items {
            refs.insert(r.node_id.clone(), r);
        }
        sh.report.borrow_mut().pull_requests_found = refs.len() as u64;
        let reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        search_status.push((*range, CoverageStatus::combine(statuses), reason));
    }
    let mut repos: Vec<RepositoryRef> = Vec::new();
    let mut seen_names = HashSet::new();
    for r in refs.values() {
        let repo = RepositoryRef::new(r.owner.clone(), r.name.clone());
        if seen_names.insert(repo.clone()) {
            repos.push(repo);
        }
    }
    drop(pr_repos.send(repos));
    let mut seen = seen.into_inner();
    let mut keys = Vec::new();
    for r in refs.values() {
        if seen.contains(&r.node_id) {
            continue;
        }
        if unchanged(r) {
            sh.report.borrow_mut().pull_requests_unchanged += 1;
        } else {
            seen.insert(r.node_id.clone());
            keys.push(key(r));
        }
    }
    for (id, key) in stale_open {
        if seen.insert(id) {
            keys.push(key);
        }
    }
    send(keys);
    Ok(search_status)
}

/// Pull requests merged since the start of `range` in repositories the
/// subject owns. `involves:` does not cover the merger, so a pull request
/// the subject only merged (such as a bot's dependency update) is found
/// this way; [`merged_by_subject`] keeps the ones the subject merged.
/// Pull requests the subject is involved in are left out: the `involves:`
/// search over the same update range already finds them.
async fn search_merged_in_owned_repos(
    sh: &Shared<'_, '_>,
    range: Period,
) -> Result<Fetched<Vec<IssueRef>>> {
    let (client, subject, opts) = (sh.client, sh.subject, sh.opts);
    let q = format!(
        "user:{0} -involves:{0} merged:>={1}",
        subject.login,
        range.start.strftime("%Y-%m-%dT%H:%M:%S%:z")
    );
    (sh.progress)(SyncProgress::Detail(format!(
        "searching pull requests: {q} updated since {}",
        range.start.strftime("%Y-%m-%d")
    )));
    Ok(client
        .search_issues(&q, IssueKind::PullRequest, range.start, opts.public_only)
        .await?)
}

/// The pull requests of `found` that the other searches did not find
/// (`known`) and that the subject merged. The search cannot tell who
/// merged, so for pull requests not already known to be unchanged, one
/// small query per 100 asks GitHub; the others are never fetched in full.
async fn merged_by_subject(
    sh: &Shared<'_, '_>,
    found: Fetched<Vec<IssueRef>>,
    known: &BTreeMap<String, IssueRef>,
    unchanged: &dyn Fn(&IssueRef) -> bool,
) -> Result<Fetched<Vec<IssueRef>>> {
    let mut statuses = vec![found.status];
    let mut reasons: Vec<String> = found.reason.into_iter().collect();
    let mut items = Vec::new();
    let mut to_check = Vec::new();
    for r in found.items {
        if known.contains_key(&r.node_id) {
            continue;
        }
        // Only a pull request kept earlier for this account can be
        // unchanged, and it was kept because the subject took part in it.
        if unchanged(&r) {
            items.push(r);
        } else {
            to_check.push(r);
        }
    }
    if !to_check.is_empty() {
        let ids: Vec<String> = to_check.iter().map(|r| r.node_id.clone()).collect();
        let mergers = sh.client.pull_request_mergers(&ids).await?;
        statuses.push(mergers.status);
        reasons.extend(mergers.reason);
        let merged_by_subject: HashSet<String> = mergers
            .items
            .into_iter()
            .filter(|(_, merger)| merger.is(sh.subject))
            .map(|(id, _)| id)
            .collect();
        items.extend(
            to_check
                .into_iter()
                .filter(|r| merged_by_subject.contains(&r.node_id)),
        );
    }
    Ok(Fetched {
        items,
        status: CoverageStatus::combine(statuses),
        reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
    })
}

/// Fetches the pull requests queued by [`search_prs`] until it is done, and
/// returns the failures, the partially fetched pull requests, and the
/// error that stopped the requests to protect the quota, if any.
async fn fetch_prs(
    sh: &Shared<'_, '_>,
    queue: futures::channel::mpsc::UnboundedReceiver<Vec<PrKey>>,
    queued: &Cell<usize>,
) -> Result<(Vec<String>, Vec<String>, Option<ApiError>)> {
    let (client, subject, opts, progress) = (sh.client, sh.subject, sh.opts, sh.progress);
    let mut pr_failures: Vec<String> = Vec::new();
    let mut pr_partial: Vec<String> = Vec::new();
    let mut stopped = None;
    let mut done = 0;
    let concurrency = opts.concurrency.clamp(1, 16);
    let mut stream = pr_batches(queue, concurrency).map(|keys| async move {
        let prs: Vec<(&str, &str, u64)> = keys
            .iter()
            .map(|(repo, num)| (repo.owner.as_str(), repo.name.as_str(), *num))
            .collect();
        let responses = client.fetch_pull_requests(&prs).await;
        keys.into_iter()
            .zip(responses)
            .map(|((repo, num), response)| (repo.owner, repo.name, num, response))
            .collect::<Vec<_>>()
    })
    .buffer_unordered(concurrency)
    .flat_map(futures::stream::iter);
    while let Some((o, n, num, res)) = stream.next().await {
        done += 1;
        progress(SyncProgress::Fetching {
            kind: DataKind::PullRequests,
            done,
            total: queued.get(),
        });
        progress(SyncProgress::Detail(format!("pull request {o}/{n}#{num}")));
        match res {
            Ok(bundle) => {
                if !bundle.status.is_complete() {
                    pr_partial.push(format!("{o}/{n}#{num}: {}", bundle.notes.join(", ")));
                }
                let batch = pr_batch(subject, bundle);
                sh.writable().await?;
                sh.store.borrow_mut().apply(&batch)?;
                sh.report.borrow_mut().pull_requests_fetched += 1;
            }
            Err(e @ ApiError::Unauthorized) => return Err(e.into()),
            // The rest fail without being sent; one failure says why.
            Err(e) if e.is_quota_stop() => {
                stopped.get_or_insert(e);
            }
            Err(e) => {
                if matches!(e, ApiError::NotFound(_) | ApiError::Forbidden(_)) {
                    // Keep earlier data but show that access was lost.
                    sh.writable().await?;
                    sh.store
                        .borrow_mut()
                        .set_repository_accessible(&o, &n, false)?;
                }
                pr_failures.push(format!("{o}/{n}#{num}: {e}"));
            }
        }
    }
    drop(stream);
    progress(SyncProgress::Fetching {
        kind: DataKind::PullRequests,
        done,
        total: queued.get(),
    });
    Ok((pr_failures, pr_partial, stopped))
}

/// The pull requests of `queue` in groups to fetch in one query each, each
/// group made when a query may start. A group takes as many of the pull
/// requests waiting as fills `concurrency` queries, at least one and at
/// most [`PULL_REQUEST_BATCH`]: several pull requests per query, but not
/// so many that fewer queries run at once than are allowed. The last ones
/// thus go in smaller queries, so a full query does not finish last.
fn pr_batches(
    queue: futures::channel::mpsc::UnboundedReceiver<Vec<PrKey>>,
    concurrency: usize,
) -> impl futures::Stream<Item = Vec<PrKey>> + Unpin {
    let waiting: std::collections::VecDeque<PrKey> = std::collections::VecDeque::new();
    Box::pin(futures::stream::unfold((queue, waiting), move |(mut queue, mut waiting)| async move {
        loop {
            match queue.try_recv() {
                Ok(keys) => waiting.extend(keys),
                Err(futures::channel::mpsc::TryRecvError::Closed) => break,
                Err(_) if waiting.is_empty() => match queue.next().await {
                    Some(keys) => waiting.extend(keys),
                    None => break,
                },
                // Nothing more queued for now.
                Err(_) => break,
            }
        }
        if waiting.is_empty() {
            return None;
        }
        let size = waiting
            .len()
            .div_ceil(concurrency)
            .clamp(1, PULL_REQUEST_BATCH);
        let batch = waiting.drain(..size).collect();
        Some((batch, (queue, waiting)))
    }))
}

/// Records pull request coverage for the searched ranges once every pull
/// request found was fetched.
async fn record_pr_coverage(
    sh: &Shared<'_, '_>,
    search_status: SearchStatus,
    pr_failures: Vec<String>,
    pr_partial: Vec<String>,
) -> Result<()> {
    let (subject, opts) = (sh.subject, sh.opts);
    for (range, status, reason) in search_status {
        let mut reasons: Vec<String> = reason.into_iter().collect();
        if !pr_failures.is_empty() {
            reasons.push(format!("{} pull request(s) failed", pr_failures.len()));
        }
        if !pr_partial.is_empty() {
            reasons.push(format!(
                "{} pull request(s) partially fetched",
                pr_partial.len()
            ));
        }
        let pr_coverage_status = if pr_failures.is_empty() && pr_partial.is_empty() {
            status
        } else {
            CoverageStatus::combine([status, CoverageStatus::Partial])
        };
        let reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        let rec = record(
            DataKind::PullRequests,
            range,
            pr_coverage_status,
            reason,
            subject,
            opts,
        );
        sh.writable().await?;
        sh.store.borrow_mut().apply(&WriteBatch {
            account: subject.login.clone(),
            coverage: rec.clone().into_iter().collect(),
            ..Default::default()
        })?;
        let mut report = sh.report.borrow_mut();
        report.stored_data |= pr_failures.is_empty();
        report.coverage.extend(rec);
    }
    let mut report = sh.report.borrow_mut();
    report.failures.extend(pr_failures);
    report.failures.extend(pr_partial);
    Ok(())
}

#[cfg(test)]
mod pr_batches_tests {
    use super::*;

    fn keys(range: std::ops::Range<u64>) -> Vec<PrKey> {
        range
            .map(|n| (RepositoryRef::new("octo", "widget"), n))
            .collect()
    }

    fn sizes(batches: &[Vec<PrKey>]) -> Vec<usize> {
        batches.iter().map(Vec::len).collect()
    }

    #[tokio::test]
    async fn the_last_pull_requests_go_in_smaller_queries() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        tx.unbounded_send(keys(0..30)).unwrap();
        tx.unbounded_send(keys(30..45)).unwrap();
        drop(tx);
        let batches: Vec<Vec<PrKey>> = pr_batches(rx, 8).collect().await;
        assert_eq!(
            sizes(&batches),
            [5, 5, 5, 4, 4, 3, 3, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1]
        );
        let numbers: Vec<u64> = batches.into_iter().flatten().map(|(_, n)| n).collect();
        assert_eq!(numbers, (0..45).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn pull_requests_queued_later_are_waited_for() {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut batches = pr_batches(rx, 2);
        tx.unbounded_send(keys(0..20)).unwrap();
        assert_eq!(batches.next().await.map(|b| b.len()), Some(5));
        tx.unbounded_send(keys(20..21)).unwrap();
        drop(tx);
        let rest: Vec<Vec<PrKey>> = batches.collect().await;
        assert_eq!(sizes(&rest), [5, 5, 3, 2, 1]);
    }
}
