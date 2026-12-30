/// One of the subject's commits whose line counts go into the totals.
struct LineCountCommit<'a> {
    event_id: &'a str,
    repository: &'a Repository,
    sha: Option<&'a str>,
    known: bool,
}

/// The subject's non-merge commits in `period` whose line counts go into
/// the totals, each once. Commits outside the period, merge commits, and
/// repositories hidden by `public_only` are skipped.
fn line_count_commits<'a>(
    ds: &'a ghusage_core::metrics::Dataset,
    subject: &Subject,
    period: Period,
    public_only: bool,
) -> Vec<LineCountCommit<'a>> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut commits = Vec::new();
    for e in &ds.events {
        if e.event_type != EventType::CommitAuthored
            || !e.actor.is(subject)
            || e.meta.is_merge_commit == Some(true)
            || !(period.contains(e.occurred_at)
                || e.meta.author_date().is_some_and(|d| period.contains(d)))
            || !seen.insert(e.event_id.as_str())
        {
            continue;
        }
        let Some(repository) = ds.repositories.get(&e.repository_id) else {
            continue;
        };
        if public_only && !repository.visibility.is_public() {
            continue;
        }
        // Commits whose changes are counted through other commits are not
        // part of the totals, so their counts are not needed.
        if !ds.counts_lines(e.event_id.as_str()) {
            continue;
        }
        commits.push(LineCountCommit {
            event_id: e.event_id.as_str(),
            repository,
            sha: e.meta.sha(),
            known: ds.commit_stats.contains_key(e.event_id.as_str()),
        });
    }
    commits
}

fn commit_ref(repository: &Repository, sha: &str) -> CommitRef {
    CommitRef {
        owner: repository.owner.clone(),
        name: repository.name.clone(),
        sha: sha.to_ascii_lowercase(),
    }
}

/// Asks GitHub for the line counts of `chunk` (commit, repository id) and
/// returns them as a batch to store, with whether GitHub returned each
/// commit it answered for.
async fn ask_line_counts(
    client: &GitHubClient,
    subject: &Subject,
    chunk: &[(CommitRef, String)],
    now: Timestamp,
) -> Result<(WriteBatch, Vec<(CommitRef, bool)>)> {
    let refs: Vec<CommitRef> = chunk.iter().map(|(c, _)| c.clone()).collect();
    let repo_of: HashMap<&CommitRef, &str> =
        chunk.iter().map(|(c, id)| (c, id.as_str())).collect();
    let answers = client.commit_line_counts(&refs).await?;
    let mut batch = WriteBatch {
        account: subject.login.clone(),
        ..Default::default()
    };
    let mut answered = Vec::new();
    for (c, counts) in answers {
        match (counts, repo_of.get(&c)) {
            (Some(counts), Some(repo_id)) => {
                batch.commit_stats.push(CommitStats {
                    repository_id: (*repo_id).to_string(),
                    sha: c.sha.clone(),
                    counts,
                    observed_at: now,
                });
                answered.push((c, true));
            }
            _ => answered.push((c, false)),
        }
    }
    Ok((batch, answered))
}

/// Commits asked for in one line count query.
const LINE_COUNT_CHUNK: usize = 500;

/// Fetches line counts for the subject's non-merge commits.
///
/// Missing counts are requested in batches of up to 100 commits per GraphQL
/// query. Existing counts are reused, and commits outside the period, merge
/// commits, and repositories hidden by `public_only` are skipped.
pub async fn fetch_line_counts(
    client: &GitHubClient,
    store: &mut Store,
    subject: &Subject,
    subject_is_viewer: bool,
    period: Period,
    public_only: bool,
    progress: &dyn Fn(SyncProgress),
) -> Result<LineCountSync> {
    let ds = store.load_dataset(subject, subject_is_viewer, Some(period))?;
    let mut report = LineCountSync::default();
    // CommitRef -> repository id, for storing the answers.
    let mut wanted: Vec<(CommitRef, String)> = Vec::new();
    for c in line_count_commits(&ds, subject, period, public_only) {
        report.commits += 1;
        if c.known {
            report.already_known += 1;
            continue;
        }
        let Some(sha) = c.sha else {
            report.unavailable += 1;
            continue;
        };
        wanted.push((commit_ref(c.repository, sha), c.repository.id.clone()));
    }
    let total = wanted.len();
    let now = Timestamp::now();
    let mut done = 0;
    for chunk in wanted.chunks(LINE_COUNT_CHUNK) {
        progress(SyncProgress::Fetching {
            kind: DataKind::Commits,
            done,
            total,
        });
        progress(SyncProgress::Detail(format!(
            "line counts of {done}/{total} commits"
        )));
        let (batch, answered) = ask_line_counts(client, subject, chunk, now).await?;
        for (_, returned) in answered {
            if returned {
                report.fetched += 1;
            } else {
                report.unavailable += 1;
            }
        }
        store.apply(&batch)?;
        done += chunk.len();
    }
    progress(SyncProgress::Fetching {
        kind: DataKind::Commits,
        done,
        total,
    });
    Ok(report)
}

/// Fetches the line counts a sync was asked for (see
/// [`SyncOptions::line_counts`]) while its other phases run, and puts the
/// result into the report; a failure does not fail the sync.
///
/// The pull requests queued by the search (`queued`) are passed on to
/// `queue`. Once the search and the commit phase are done, the counts of
/// commits in repositories with no pull request to fetch are asked for:
/// pull request data can provide a commit's counts or leave it out of the
/// totals, so the other commits wait until the pull request phase is done
/// (`prs_done`). The result is the same as [`fetch_line_counts`] after the
/// sync, and no commit is asked for twice.
async fn sync_line_counts(
    sh: &Shared<'_, '_>,
    mut queued: futures::channel::mpsc::UnboundedReceiver<Vec<PrKey>>,
    queue: PrQueue,
    commits_done: tokio::sync::oneshot::Receiver<()>,
    prs_done: tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    let mut pending: HashSet<RepositoryRef> = HashSet::new();
    while let Some(keys) = queued.next().await {
        pending.extend(keys.iter().map(|(repo, _)| repo.clone()));
        drop(queue.unbounded_send(keys));
    }
    drop(queue);
    // Each receiver ends when its phase is done, either way.
    drop(commits_done.await);
    let mut asked: HashMap<String, bool> = HashMap::new();
    let early = sync_line_counts_of(sh, &mut asked, &|repo| {
        !pending.contains(&RepositoryRef::new(repo.owner.as_str(), repo.name.as_str()))
    })
    .await;
    drop(prs_done.await);
    let counted = match early {
        Ok(_) => sync_line_counts_of(sh, &mut asked, &|_| true).await,
        Err(e) => Err(e),
    };
    let mut report = sh.report.borrow_mut();
    match counted {
        Ok(c) => report.diff_stats = Some(c),
        Err(e) => report.line_count_error = Some(e),
    }
    Ok(())
}

/// Asks for the missing line counts of commits in repositories that
/// `include` accepts, apart from those in `asked` (event id -> whether
/// GitHub returned them), which it extends. Commits in `asked` are
/// reported as fetched or unavailable.
async fn sync_line_counts_of(
    sh: &Shared<'_, '_>,
    asked: &mut HashMap<String, bool>,
    include: &dyn Fn(&Repository) -> bool,
) -> Result<LineCountSync> {
    let (subject, opts) = (sh.subject, sh.opts);
    let mut report = LineCountSync::default();
    let mut wanted: Vec<(CommitRef, String)> = Vec::new();
    let mut event_ids: HashMap<CommitRef, String> = HashMap::new();
    {
        let ds = sh.store.borrow().load_dataset(
            subject,
            opts.subject_is_viewer,
            Some(opts.period),
        )?;
        for c in line_count_commits(&ds, subject, opts.period, opts.public_only) {
            report.commits += 1;
            match asked.get(c.event_id) {
                Some(true) => report.fetched += 1,
                Some(false) => report.unavailable += 1,
                None if c.known => report.already_known += 1,
                None => match c.sha {
                    None => report.unavailable += 1,
                    Some(sha) if include(c.repository) => {
                        let r = commit_ref(c.repository, sha);
                        event_ids.insert(r.clone(), c.event_id.to_string());
                        wanted.push((r, c.repository.id.clone()));
                    }
                    Some(_) => {}
                },
            }
        }
    }
    let total = wanted.len();
    let now = Timestamp::now();
    let mut done = 0;
    for chunk in wanted.chunks(LINE_COUNT_CHUNK) {
        (sh.progress)(SyncProgress::Detail(format!(
            "line counts of {done}/{total} commits"
        )));
        let (batch, answered) = ask_line_counts(sh.client, subject, chunk, now).await?;
        for (c, returned) in answered {
            if returned {
                report.fetched += 1;
            } else {
                report.unavailable += 1;
            }
            if let Some(id) = event_ids.remove(&c) {
                asked.insert(id, returned);
            }
        }
        sh.writable().await?;
        sh.store.borrow_mut().apply(&batch)?;
        done += chunk.len();
    }
    Ok(report)
}
