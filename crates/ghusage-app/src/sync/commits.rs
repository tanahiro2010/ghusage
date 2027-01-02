use std::fmt::Write as _;

/// Repository id, creation and last update of a cached pull request.
type CachedPr = (String, Timestamp, Option<Timestamp>);

/// Most repository names listed in a coverage reason.
const MAX_NAMED_REPOS: usize = 5;

fn name_repos(names: &[String]) -> String {
    let mut s = names
        .iter()
        .take(MAX_NAMED_REPOS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > MAX_NAMED_REPOS {
        let _ = write!(s, " and {} more", names.len() - MAX_NAMED_REPOS);
    }
    s
}
async fn persist_commit_range(
    sh: &Shared<'_, '_>,
    range: Period,
    mut found: BTreeMap<EventId, CommitRecord>,
    unconfirmed: Vec<CommitRecord>,
    cached: &[ghusage_storage::StoredCommit],
    related: &Related<'_>,
    known_repos: &mut HashMap<String, Repository>,
    pushed: &[PushedRepository],
    mut statuses: Vec<CoverageStatus>,
    mut reasons: Vec<String>,
    inaccessible: Vec<RepositoryRef>,
    failed: Vec<String>,
    resumed: Vec<Repository>,
) -> Result<()> {
    let (client, subject, opts, progress) = (sh.client, sh.subject, sh.opts, sh.progress);
    let known = &*known_repos;
    let mut related_shas: HashSet<String> = found
        .values()
        .filter_map(commit_sha)
        .map(str::to_owned)
        .collect();
    related_shas.extend(
        cached
            .iter()
            .filter(|c| related.contains_id(&c.repository_id, known))
            .map(|c| c.sha.clone()),
    );
    let mut copies = 0;
    for c in unconfirmed {
        if commit_sha(&c).is_some_and(|sha| related_shas.contains(sha)) {
            copies += 1;
        } else {
            found.entry(c.event.event_id.clone()).or_insert(c);
        }
    }
    if copies > 0 {
        progress(SyncProgress::Detail(format!(
            "skipping {copies} commit(s) found by search that copy commits of related repositories"
        )));
    }
    let stale_copies: Vec<(String, String)> = cached
        .iter()
        .filter(|c| matches!(c.source, Source::Search | Source::Rest))
        .filter(|c| !related.contains_id(&c.repository_id, known))
        .filter(|c| related_shas.contains(&c.sha))
        .map(|c| (c.repository_id.clone(), c.sha.clone()))
        .collect();
    if !inaccessible.is_empty() {
        for repo in &inaccessible {
            sh.writable().await?;
            sh.store
                .borrow_mut()
                .set_repository_accessible(&repo.owner, &repo.name, false)?;
        }
        let names: Vec<String> = inaccessible
            .iter()
            .map(|repo| format!("{}/{}", repo.owner, repo.name))
            .collect();
        statuses.push(CoverageStatus::Partial);
        reasons.push(format!(
            "{} repositories not accessible: {}",
            names.len(),
            name_repos(&names)
        ));
    }
    if !failed.is_empty() {
        statuses.push(CoverageStatus::Partial);
        reasons.push(format!(
            "listing commits failed for {} repositories: {}",
            failed.len(),
            name_repos(&failed)
        ));
    }
    sh.report.borrow_mut().commits_found += found.len() as u64;
    let mut batch = WriteBatch {
        account: subject.login.clone(),
        removed_cursor_prefixes: vec![listing_prefix(opts)],
        ..Default::default()
    };
    add_commits(&mut batch, found.into_values().collect());
    // As an uninterrupted sync would, with the repository as listed now.
    for repo in resumed {
        if !batch.repositories.iter().any(|r| r.id == repo.id) {
            batch.repositories.push(repo);
        }
    }
    // Repositories whose permission is unknown are looked up concurrently,
    // each answer used for the repository it was asked for.
    let mut pending = Vec::new();
    for (i, repo) in batch.repositories.iter_mut().enumerate() {
        // Commit search tells private and internal repositories apart only
        // as private; the repository list has the visibility.
        if let Some(p) = pushed.iter().find(|p| p.repository.id == repo.id) {
            *repo = p.repository.clone();
        }
        if let Some(permission) = known_permission(known_repos, repo) {
            repo.viewer_permission = Some(permission);
            repo.accessible = true;
        } else {
            pending.push(i);
        }
    }
    let lookups: Vec<RepositoryRef> = pending
        .iter()
        .map(|&i| &batch.repositories[i])
        .filter(|repo| repo.viewer_permission.is_none())
        .map(|repo| RepositoryRef::new(repo.owner.clone(), repo.name.clone()))
        .collect();
    let mut details = repository_details(client, opts, lookups).await.into_iter();
    // Repositories whose permission stays unknown because the lookup
    // failed: whether they are the subject's cannot be told.
    let mut unresolved: Vec<(String, ApiError)> = Vec::new();
    for &i in &pending {
        let repo = &mut batch.repositories[i];
        if repo.viewer_permission.is_none() {
            match details.next().expect("one lookup per repository") {
                // The commits found by search refer to the repository by
                // its id. A name that now leads to another repository keeps
                // the one found by search.
                Ok(full) if full.id == repo.id => *repo = full,
                Ok(full) => tracing::debug!(
                    searched_id = %repo.id,
                    returned_id = %full.id,
                    "repository lookup answered with another repository; keeping the one found by search"
                ),
                Err(e) if e.is_auth() || e.is_quota_stop() => return Err(e.into()),
                // The repository is gone or not visible: there is nothing
                // more to learn about it.
                Err(ApiError::NotFound(_)) => {}
                Err(error) => unresolved.push((repo.full_name(), error)),
            }
        }
        known_repos.insert(repo.id.clone(), repo.clone());
    }
    if let Some((_, error)) = unresolved.first() {
        let names: Vec<String> = unresolved.iter().map(|(name, _)| name.clone()).collect();
        statuses.push(CoverageStatus::Partial);
        reasons.push(format!(
            "looking up {} repositories failed: {} ({error})",
            names.len(),
            name_repos(&names)
        ));
    }
    let status = CoverageStatus::combine(statuses);
    let reason = (!reasons.is_empty()).then(|| reasons.join("; "));
    let rec = record(DataKind::Commits, range, status, reason, subject, opts);
    batch.coverage.extend(rec.clone());
    if !stale_copies.is_empty() {
        sh.writable().await?;
        sh.store
            .borrow_mut()
            .remove_listed_commits(&subject.login, &stale_copies)?;
    }
    sh.writable().await?;
    sh.store.borrow_mut().apply(&batch)?;
    sh.report.borrow_mut().coverage.extend(rec);
    Ok(())
}

/// The viewer's permission on `repo` if a known repository has it.
fn known_permission(
    known_repos: &HashMap<String, Repository>,
    repo: &Repository,
) -> Option<String> {
    known_repos
        .get(&repo.id)
        .and_then(|known| known.viewer_permission.clone())
}

/// Finds a repository by owner and name among known ones.
fn find_repo<'a>(
    repos: &'a HashMap<String, Repository>,
    owner: &str,
    name: &str,
) -> Option<&'a Repository> {
    repos
        .values()
        .find(|r| r.owner.eq_ignore_ascii_case(owner) && r.name.eq_ignore_ascii_case(name))
}

/// Repositories the subject is known to be related to other than through
/// commits: owned by the subject, in the subject's repository list, or with
/// pull requests or issues of the subject.
///
/// Commit search also finds the subject's commits in repositories whose
/// relation cannot be confirmed from that metadata. Some are legitimate,
/// such as a repository another user owns that the subject pushes to
/// directly as a collaborator (not in the list of `--user`). Others only
/// hold a copy of the subject's commits, such as a project uploaded again
/// as a new repository instead of forked (GitHub does not mark those as
/// forks). The two cannot always be told apart, so search results in those
/// repositories are kept, except copies: commits whose SHA is also found in
/// a related repository.
struct Related<'a> {
    login: &'a str,
    ids: HashSet<String>,
    /// Lowercase `owner/name` of repositories known only by name.
    names: HashSet<String>,
}

impl Related<'_> {
    fn contains(&self, r: &Repository) -> bool {
        r.owner.eq_ignore_ascii_case(self.login)
            || self.ids.contains(&r.id)
            || self.names.contains(&r.full_name().to_ascii_lowercase())
    }

    /// Whether the repository with `id` is related; one that is not known
    /// at all is not.
    fn contains_id(&self, id: &str, known: &HashMap<String, Repository>) -> bool {
        self.ids.contains(id) || known.get(id).is_some_and(|r| self.contains(r))
    }
}

/// Repository details of `repos`, looked up in batches, several at once (up
/// to the sync's concurrency), in the order of `repos`.
async fn repository_details(
    client: &GitHubClient,
    opts: &SyncOptions,
    repos: Vec<RepositoryRef>,
) -> Vec<std::result::Result<Repository, ApiError>> {
    let concurrency = opts.concurrency.clamp(1, 16);
    let batch = repos.len().div_ceil(concurrency).clamp(1, REPOSITORY_BATCH);
    futures::stream::iter(repos.chunks(batch).map(|chunk| async move {
        let names: Vec<(&str, &str)> = chunk
            .iter()
            .map(|r| (r.owner.as_str(), r.name.as_str()))
            .collect();
        client.repositories(&names).await
    }))
    .buffered(concurrency)
    .flat_map(futures::stream::iter)
    .collect()
    .await
}

/// Resolves repositories referenced by pull requests into repository ids.
/// Those not known locally are looked up concurrently, each name once.
async fn resolve_pr_repositories(
    client: &GitHubClient,
    opts: &SyncOptions,
    known_repos: &mut HashMap<String, Repository>,
    pushed: &[PushedRepository],
    pr_repos: &[RepositoryRef],
) -> Result<(HashSet<String>, Vec<String>)> {
    let mut ids = HashSet::new();
    // References not known locally with their lowercase names, and the
    // repositories to look up, one per name.
    let mut remote = Vec::new();
    let mut lookups: Vec<RepositoryRef> = Vec::new();
    let mut lookup_names: Vec<String> = Vec::new();
    for reference in pr_repos {
        let (owner, name) = (&reference.owner, &reference.name);
        let local = find_repo(known_repos, owner, name).cloned().or_else(|| {
            pushed
                .iter()
                .map(|p| &p.repository)
                .find(|r| r.owner.eq_ignore_ascii_case(owner) && r.name.eq_ignore_ascii_case(name))
                .cloned()
        });
        if let Some(repo) = local {
            ids.insert(repo.id.clone());
            known_repos.entry(repo.id.clone()).or_insert(repo);
            continue;
        }
        let key = format!("{owner}/{name}").to_ascii_lowercase();
        if !lookup_names.contains(&key) {
            lookup_names.push(key.clone());
            lookups.push(reference.clone());
        }
        remote.push((reference, key));
    }
    let details: HashMap<String, _> = lookup_names
        .into_iter()
        .zip(repository_details(client, opts, lookups).await)
        .collect();
    let fatal = details
        .values()
        .filter_map(|d| d.as_ref().err())
        .find(|e| e.is_auth() || e.is_quota_stop());
    if let Some(e) = fatal {
        return Err(e.clone().into());
    }
    let mut unresolved = Vec::new();
    for (reference, key) in remote {
        match &details[&key] {
            Ok(repo) => {
                ids.insert(repo.id.clone());
                known_repos.insert(repo.id.clone(), repo.clone());
            }
            Err(_) => unresolved.push(format!("{}/{}", reference.owner, reference.name)),
        }
    }
    Ok((ids, unresolved))
}

/// The lowercase SHA of a commit, from its event id (`commit:{repo}:{sha}`).
fn commit_sha(c: &CommitRecord) -> Option<&str> {
    c.event
        .event_id
        .as_str()
        .rsplit_once(':')
        .map(|(_, sha)| sha)
}

/// Syncs commits for `ranges`: commit search, plus the commits list of the
/// default branch of every repository the subject pushed to (repository
/// listing), had commits found by search in, or has pull requests in.
/// Both sources produce the same event ids, so a commit found by both is
/// stored once. In repositories that are not [`Related`], search results
/// are used as they are, without listing, and copies are left out.
///
/// The default branches of repositories the cache already links to a range
/// are listed right away, before the repository list arrives (see
/// [`EarlyListings`]).
async fn sync_commits(
    sh: &Shared<'_, '_>,
    ranges: &[Period],
    cached_prs: &[CachedPr],
    cached_issue_repos: &HashSet<String>,
    pr_repos: tokio::sync::oneshot::Receiver<Vec<RepositoryRef>>,
    issue_repos: tokio::sync::oneshot::Receiver<Vec<RepositoryRef>>,
    known_repos: HashMap<String, Repository>,
) -> Result<()> {
    let (early, jobs) =
        EarlyListings::plan(sh, ranges, cached_prs, cached_issue_repos, &known_repos)?;
    let listing = list_early(sh, jobs);
    let synced = sync_listed_commits(
        sh,
        ranges,
        cached_prs,
        cached_issue_repos,
        pr_repos,
        issue_repos,
        known_repos,
        &early,
    );
    // The early listings are not waited for once the commits are synced:
    // the rest were not needed. Both are boxed to keep the sync future small.
    let (synced, listing) = (Box::pin(synced), Box::pin(listing));
    match futures::future::select(synced, listing).await {
        futures::future::Either::Left((result, _)) => result,
        futures::future::Either::Right(((), synced)) => synced.await,
    }
}

async fn sync_listed_commits(
    sh: &Shared<'_, '_>,
    ranges: &[Period],
    cached_prs: &[CachedPr],
    cached_issue_repos: &HashSet<String>,
    pr_repos: tokio::sync::oneshot::Receiver<Vec<RepositoryRef>>,
    issue_repos: tokio::sync::oneshot::Receiver<Vec<RepositoryRef>>,
    mut known_repos: HashMap<String, Repository>,
    early: &EarlyListings,
) -> Result<()> {
    let (client, subject, opts, progress) = (sh.client, sh.subject, sh.opts, sh.progress);
    let known_repos = &mut known_repos;
    let Some(earliest) = ranges.iter().map(|r| r.start).min() else {
        return Ok(());
    };
    progress(SyncProgress::Searching(DataKind::Commits));
    // Repositories pushed to since the earliest range, newest first.
    let user = (!opts.subject_is_viewer).then_some(subject.login.as_str());
    progress(SyncProgress::Detail(
        "listing repositories with recent pushes".into(),
    ));
    progress(SyncProgress::Detail("searching commits".into()));
    // Every range's commit search runs alongside the repository list and the
    // listing of the default branches of the repositories in it, which
    // depend on no search. A search that waits for a rate limit (this one or
    // that of pull requests or issues) does not hold them up. The commit
    // search of a range starts once that range is listed, and leaves out the
    // repositories the listing read completely.
    //
    // The subject's own repositories are left out of the search when the
    // repository list has them all: a commit dated in a range was pushed
    // after the range started, so its repository is listed for the range.
    // For another user the list only has public repositories.
    let own_listed = opts.subject_is_viewer || opts.public_only;
    let scope = if own_listed {
        CommitSearchScope::OthersRepositories
    } else {
        CommitSearchScope::All
    };
    let known = &*known_repos;
    let (listed_senders, listed_receivers): (Vec<_>, Vec<_>) =
        ranges.iter().map(|_| tokio::sync::oneshot::channel()).unzip();
    let searches = async {
        let searches = ranges.iter().zip(listed_receivers).map(|(range, listed)| {
            async move {
                // Nothing is sent when listing failed the whole sync.
                let excluded: Vec<String> = listed.await.unwrap_or_default();
                client
                    .search_commits_in(
                        &subject.login,
                        *range,
                        opts.public_only,
                        scope,
                        &excluded,
                    )
                    .await
            }
        });
        futures::future::try_join_all(searches)
            .await
        .map_err(AppError::from)
    };
    let pushed_listings = async {
        let (pushed, listing_failure) = match client.pushed_repositories(user, earliest).await {
            Ok(list) => (list, None),
            Err(e) if e.is_auth() || e.is_quota_stop() => return Err(e.into()),
            Err(e) => (Vec::new(), Some(format!("repository list failed: {e}"))),
        };
        let mut listings = Vec::with_capacity(ranges.len());
        for (range, excluded) in ranges.iter().zip(listed_senders) {
            let candidates = pushed_candidates(&pushed, *range);
            let mut listed = Listings {
                repository_ids: candidates.keys().cloned().collect(),
                ..Listings::default()
            };
            let to_list = listable(candidates.into_values(), opts);
            let total = to_list.len();
            list_default_branches(
                sh,
                *range,
                to_list,
                total,
                &mut listed,
                early,
                known,
                &pushed,
                Some(excluded),
            )
            .await?;
            listings.push(listed);
        }
        Ok((pushed, listing_failure, listings))
    };
    let (searches, (pushed, listing_failure, listings)) =
        tokio::try_join!(searches, pushed_listings)?;
    // The repository list gives the viewer's permission, so repositories in
    // it need no lookup.
    for p in &pushed {
        known_repos
            .entry(p.repository.id.clone())
            .or_insert_with(|| p.repository.clone());
    }
    let mut searches = searches.into_iter();
    let mut listings = listings.into_iter();
    // A pull request or issue search that failed sends nothing. Its phase
    // records the failure; here the repositories it would have found are
    // unknown, so the commits are not complete: some repositories may not be
    // listed, or not be known to be related.
    let mut unknown_relations = Vec::new();
    let pr_repos = pr_repos.await.unwrap_or_else(|_| {
        unknown_relations.push(
            "repositories of pull requests unknown (pull request search failed)".to_owned(),
        );
        Vec::new()
    });
    // Repositories of pull requests found by this sync.
    let (pr_repo_ids, unresolved) =
        resolve_pr_repositories(client, opts, known_repos, &pushed, &pr_repos).await?;
    let issue_repos = issue_repos.await.unwrap_or_else(|_| {
        unknown_relations
            .push("repositories of issues unknown (issue search failed)".to_owned());
        Vec::new()
    });
    let related = Related {
        login: &subject.login,
        ids: pushed
            .iter()
            .map(|p| p.repository.id.clone())
            .chain(pr_repo_ids.iter().cloned())
            .chain(cached_prs.iter().map(|(id, _, _)| id.clone()))
            .chain(cached_issue_repos.iter().cloned())
            .collect(),
        names: unresolved
            .iter()
            .cloned()
            .chain(issue_repos.iter().map(|repo| format!("{}/{}", repo.owner, repo.name)))
            .map(|n| n.to_ascii_lowercase())
            .collect(),
    };

    for range in ranges {
        let range = *range;
        let fetched = searches.next().expect("one commit search per range");
        let listed = listings.next().expect("one listing per range");
        sync_commit_range(
            sh,
            range,
            fetched,
            listed,
            &pushed,
            &pr_repo_ids,
            cached_prs,
            listing_failure.as_ref(),
            &unresolved,
            &unknown_relations,
            &related,
            known_repos,
            early,
            own_listed,
        )
        .await?;
    }
    Ok(())
}

async fn sync_commit_range(
    sh: &Shared<'_, '_>,
    range: Period,
    mut fetched: Fetched<Vec<CommitRecord>>,
    mut listed: Listings,
    pushed: &[PushedRepository],
    pr_repo_ids: &HashSet<String>,
    cached_prs: &[CachedPr],
    listing_failure: Option<&String>,
    unresolved: &[String],
    unknown_relations: &[String],
    related: &Related<'_>,
    known_repos: &mut HashMap<String, Repository>,
    early: &EarlyListings,
    own_listed: bool,
) -> Result<()> {
    let (subject, opts) = (sh.subject, sh.opts);
    // The search left the subject's own repositories to the repository
    // list. When the list failed they are searched, and those search finds
    // are listed as before.
    let mut own_searched = !own_listed;
    if !own_searched && listing_failure.is_some() {
        let own = search_own_commits(sh, range).await?;
        fetched = combine_fetched(fetched, own);
        own_searched = true;
    }
            // Search results in repositories not known to be related are used as
        // they are: listing their default branches could fail or take long
        // for a huge copy, and could not tell copies apart either.
        let (items, unconfirmed): (Vec<CommitRecord>, Vec<CommitRecord>) = fetched
            .items
            .into_iter()
            .partition(|c| related.contains(&c.repository));
        let cached = sh.store.borrow().commits_in(&subject.login, range)?;
        let mut statuses = vec![fetched.status];
        let mut reasons: Vec<String> = fetched.reason.into_iter().collect();
        if let Some(f) = listing_failure {
            statuses.push(CoverageStatus::Partial);
            reasons.push(f.clone());
        }
        for unknown in unknown_relations {
            statuses.push(CoverageStatus::Partial);
            reasons.push(unknown.clone());
        }
        if !unresolved.is_empty() {
            statuses.push(CoverageStatus::Partial);
            reasons.push(format!(
                "could not look up pull request repositories: {}",
                name_repos(unresolved)
            ));
        }

        // Candidate repositories for this range. Those from the repository
        // list come first and were listed already.
        let mut candidates = pushed_candidates(pushed, range);
        for c in &items {
            candidates
                .entry(c.repository.id.clone())
                .or_insert_with(|| c.repository.clone());
        }
        for id in pr_repo_ids.iter().chain(cached_pr_repo_ids(cached_prs, range)) {
            if let Some(r) = known_repos.get(id) {
                candidates.entry(id.clone()).or_insert_with(|| r.clone());
            }
        }
        candidates.retain(|id, _| !listed.repository_ids.contains(id));
        let to_list = listable(candidates.into_values(), opts);
        let total = listed.done + to_list.len();
        list_default_branches(
            sh,
            range,
            to_list,
            total,
            &mut listed,
            early,
            known_repos,
            pushed,
            None,
        )
        .await?;

        let mut found: BTreeMap<EventId, CommitRecord> = BTreeMap::new();
        for c in items {
            found.insert(c.event.event_id.clone(), c);
        }
        for c in listed.found {
            found.entry(c.event.event_id.clone()).or_insert(c);
        }
        statuses.extend(listed.statuses);
        reasons.extend(listed.reasons);
        // A failed or partial listing of one of the subject's own
        // repositories may have missed commits that search finds.
        if !own_searched && listed.own_incomplete {
            let own = search_own_commits(sh, range).await?;
            statuses.push(own.status);
            reasons.extend(own.reason);
            for c in own.items {
                found.entry(c.event.event_id.clone()).or_insert(c);
            }
        }

        persist_commit_range(
            sh,
            range,
            found,
            unconfirmed,
            &cached,
            related,
            known_repos,
            pushed,
            statuses,
            reasons,
            listed.inaccessible,
            listed.failed,
            listed.resumed,
        )
    .await?;
    Ok(())
}

/// Commits of the subject found by search in the subject's own repositories.
async fn search_own_commits(
    sh: &Shared<'_, '_>,
    range: Period,
) -> Result<Fetched<Vec<CommitRecord>>> {
    let (subject, opts) = (sh.subject, sh.opts);
    (sh.progress)(SyncProgress::Detail(
        "searching commits in own repositories".into(),
    ));
    Ok(sh
        .client
        .search_commits_in(
            &subject.login,
            range,
            opts.public_only,
            CommitSearchScope::OwnRepositories,
            &[],
        )
        .await?)
}

/// The results of two searches of the same range.
fn combine_fetched(
    a: Fetched<Vec<CommitRecord>>,
    b: Fetched<Vec<CommitRecord>>,
) -> Fetched<Vec<CommitRecord>> {
    let mut items = a.items;
    items.extend(b.items);
    Fetched {
        items,
        status: CoverageStatus::combine([a.status, b.status]),
        reason: match (a.reason, b.reason) {
            (Some(a), Some(b)) => Some(format!("{a}; {b}")),
            (a, b) => a.or(b),
        },
    }
}

/// Repository ids of the cached pull requests that may have activity in
/// `range`.
fn cached_pr_repo_ids(cached_prs: &[CachedPr], range: Period) -> impl Iterator<Item = &String> {
    cached_prs
        .iter()
        .filter(move |(_, created, updated)| {
            *created < range.end && updated.is_none_or(|u| u >= range.start)
        })
        .map(|(id, _, _)| id)
}

/// Repositories of the repository list pushed to since the start of `range`,
/// by id.
fn pushed_candidates(pushed: &[PushedRepository], range: Period) -> BTreeMap<String, Repository> {
    pushed
        .iter()
        .filter(|p| p.pushed_at.is_some_and(|t| t >= range.start))
        .map(|p| (p.repository.id.clone(), p.repository.clone()))
        .collect()
}

/// The candidates whose default branch is listed. Forks repeat the commits
/// of their upstream repository, and commit search leaves them out too.
fn listable(candidates: impl Iterator<Item = Repository>, opts: &SyncOptions) -> Vec<Repository> {
    candidates
        .filter(|r| !r.is_fork)
        .filter(|r| !opts.public_only || r.visibility.is_public())
        .collect()
}

/// Default branch listings of one range.
#[derive(Default)]
struct Listings {
    /// Candidate repositories already handled, listed or not.
    repository_ids: HashSet<String>,
    /// Repositories listed so far.
    done: usize,
    found: Vec<CommitRecord>,
    statuses: Vec<CoverageStatus>,
    reasons: Vec<String>,
    inaccessible: Vec<RepositoryRef>,
    failed: Vec<String>,
    /// Repositories with commits listed by an interrupted sync.
    resumed: Vec<Repository>,
    /// Whether a listing of one of the subject's own repositories failed or
    /// was partial.
    own_incomplete: bool,
}

/// Lists the subject's commits on the default branches of `repos` in
/// `range` into `listed`, `total` being the number of listings of the range.
/// A listing started early is used instead of listing again, and what an
/// interrupted sync listed already is not listed again (see
/// [`ListedBefore`]).
///
/// `excluded` receives, as soon as every listing has been read and before
/// they are all stored (which waits for the subject to be confirmed), the
/// repositories commit search can leave out (see [`excludable`]).
async fn list_default_branches(
    sh: &Shared<'_, '_>,
    range: Period,
    repos: Vec<Repository>,
    total: usize,
    listed: &mut Listings,
    early: &EarlyListings,
    known: &HashMap<String, Repository>,
    pushed: &[PushedRepository],
    excluded: Option<tokio::sync::oneshot::Sender<Vec<String>>>,
) -> Result<()> {
    let (client, subject, opts, progress) = (sh.client, sh.subject, sh.opts, sh.progress);
    let mut jobs = Vec::new();
    for repo in repos {
        let before = ListedBefore::load(sh, &repo.id, range)?;
        if before.as_ref().is_some_and(|b| b.had_commits) {
            listed.resumed.push(repo.clone());
        }
        let pushed_at = pushed
            .iter()
            .find(|p| p.repository.id == repo.id)
            .and_then(|p| p.pushed_at);
        let to_list = match &before {
            Some(before) => before.left_to_list(range, pushed_at, opts.overlap),
            None => Some(range),
        };
        match to_list {
            Some(period) => jobs.push((repo, period, before)),
            None => listed.done += 1,
        }
    }
    progress(SyncProgress::Fetching {
        kind: DataKind::Commits,
        done: listed.done,
        total,
    });
    let mut stream = futures::stream::iter(jobs.into_iter().map(|(repo, period, before)| {
        let started = early.take(range, &repo);
        async move {
            let res = match started {
                Some(started) => started.await.ok(),
                None => None,
            };
            let res = match res {
                Some(res) => res.map(|mut found| {
                    // The same commits, with the repository as listed now.
                    for c in &mut found.items {
                        c.repository = repo.clone();
                    }
                    found
                }),
                None => {
                    client
                        .default_branch_commits(&repo, &subject.login, period)
                        .await
                }
            };
            (repo, before, res)
        }
    }))
    .buffer_unordered(opts.concurrency.clamp(1, 16));
    let (read_sender, mut read) = futures::channel::mpsc::unbounded();
    let reading = async move {
        let mut complete = Vec::new();
        while let Some((repo, before, res)) = stream.next().await {
            if let Some(count) = excludable(&repo, &subject.login, before.as_ref(), &res) {
                complete.push((count, repo.full_name()));
            }
            // The receiver is only gone once storing failed.
            read_sender.unbounded_send((repo, before, res)).ok();
        }
        if let Some(excluded) = excluded {
            complete.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            excluded.send(complete.into_iter().map(|(_, name)| name).collect()).ok();
        }
        Ok::<_, AppError>(())
    };
    let storing = async {
    while let Some((repo, before, res)) = read.next().await {
        listed.done += 1;
        let own = repo.owner.eq_ignore_ascii_case(&subject.login);
        if own && !res.as_ref().is_ok_and(|found| found.status.is_complete()) {
            listed.own_incomplete = true;
        }
        progress(SyncProgress::Fetching {
            kind: DataKind::Commits,
            done: listed.done,
            total,
        });
        progress(SyncProgress::Detail(res.as_ref().map_or_else(
            |_| format!("commits in {}: failed", repo.full_name()),
            |found| {
                format!(
                    "commits in {}: {} found",
                    repo.full_name(),
                    found.items.len()
                )
            },
        )));
        match res {
            Ok(found) => {
                if found.status.is_complete() {
                    store_listing(sh, range, &repo, before, &found.items, known).await?;
                }
                listed.statuses.push(found.status);
                listed.reasons.extend(found.reason);
                listed.found.extend(found.items);
            }
            Err(e) if e.is_auth() || e.is_quota_stop() => return Err(e.into()),
            Err(ApiError::NotFound(_) | ApiError::Forbidden(_)) => {
                listed
                    .inaccessible
                    .push(RepositoryRef::new(repo.owner.clone(), repo.name));
            }
            Err(e) => listed.failed.push(format!("{}: {e}", repo.full_name())),
        }
    }
        Ok(())
    };
    tokio::try_join!(reading, storing)?;
    Ok(())
}

/// The number of commits listed, when commit search need not return those of
/// `repo`: another owner's repository whose whole range this sync listed
/// completely. What an interrupted sync listed (`before`) is not in the
/// result, and the subject's own repositories are not searched anyway.
fn excludable(
    repo: &Repository,
    login: &str,
    before: Option<&ListedBefore>,
    res: &std::result::Result<Fetched<Vec<CommitRecord>>, ApiError>,
) -> Option<usize> {
    let found = res.as_ref().ok()?;
    let whole = before.is_none() && found.status.is_complete();
    let others = !repo.owner.eq_ignore_ascii_case(login);
    (whole && others && !found.items.is_empty()).then_some(found.items.len())
}

/// Stores the commits of one complete default branch listing of `repo` in
/// `range`, and that the listing finished. A repository whose permission is
/// not known yet is left to the range, which looks it up, so that it is
/// never stored without one.
async fn store_listing(
    sh: &Shared<'_, '_>,
    range: Period,
    repo: &Repository,
    before: Option<ListedBefore>,
    commits: &[CommitRecord],
    known: &HashMap<String, Repository>,
) -> Result<()> {
    let listing = match before {
        Some(before) => ListedBefore {
            end: range.end,
            had_commits: before.had_commits || !commits.is_empty(),
            ..before
        },
        None => ListedBefore {
            start: range.start,
            end: range.end,
            listed_at: sh.opts.now,
            had_commits: !commits.is_empty(),
        },
    };
    let mut batch = WriteBatch {
        account: sh.subject.login.clone(),
        cursors: vec![(listing_key(sh.opts, &repo.id), listing.to_string())],
        ..Default::default()
    };
    add_commits(&mut batch, commits.to_vec());
    for repo in &mut batch.repositories {
        if let Some(permission) = known_permission(known, repo) {
            repo.viewer_permission = Some(permission);
            repo.accessible = true;
        }
    }
    if batch
        .repositories
        .iter()
        .any(|r| r.viewer_permission.is_none())
    {
        return Ok(());
    }
    sh.writable().await?;
    sh.store.borrow_mut().apply(&batch)?;
    Ok(())
}

fn listing_prefix(opts: &SyncOptions) -> String {
    let mode = if opts.public_only { "public" } else { "all" };
    format!("commit_listing:{mode}:")
}

fn listing_key(opts: &SyncOptions, repository_id: &str) -> String {
    format!("{}{repository_id}", listing_prefix(opts))
}

/// Allowance between GitHub's clock, which gives push times, and the local
/// one, which gives the start of a listing.
const PUSH_TIME_MARGIN: SignedDuration = SignedDuration::from_hours(1);

/// A default branch listing, already stored, of an earlier sync whose
/// commit range was not stored. Kept per account and sync mode until the
/// range is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ListedBefore {
    start: Timestamp,
    end: Timestamp,
    /// When the sync that first listed the period started.
    listed_at: Timestamp,
    had_commits: bool,
}

impl ListedBefore {
    /// The listing of `repository_id` usable for `range`: one that starts
    /// at or before the range and reaches into it.
    fn load(sh: &Shared<'_, '_>, repository_id: &str, range: Period) -> Result<Option<Self>> {
        if sh.opts.full {
            return Ok(None);
        }
        let stored = sh
            .store
            .borrow()
            .cursor(&sh.subject.login, &listing_key(sh.opts, repository_id))?;
        Ok(stored
            .and_then(|value| value.parse::<Self>().ok())
            // The listing saw nothing after it started, even when its
            // period ends later.
            .map(|b| Self {
                end: b.end.min(b.listed_at),
                ..b
            })
            .filter(|b| (b.start..b.end).contains(&range.start)))
    }

    /// What is left to list of `range` for a repository last pushed to at
    /// `pushed_at`, from `overlap` before the end of the listing.
    fn left_to_list(
        &self,
        range: Period,
        pushed_at: Option<Timestamp>,
        overlap: SignedDuration,
    ) -> Option<Period> {
        // A commit dated after the end of the listing is pushed after it.
        let since = self.listed_at.min(self.end) - PUSH_TIME_MARGIN;
        let unchanged = pushed_at.is_some_and(|t| t < since);
        if self.end >= range.end || unchanged {
            return None;
        }
        let start = (self.end - overlap).max(range.start);
        Some(Period {
            start,
            end: range.end,
        })
    }
}

impl std::fmt::Display for ListedBefore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} {} {}",
            self.start,
            self.end,
            self.listed_at,
            u8::from(self.had_commits)
        )
    }
}

impl std::str::FromStr for ListedBefore {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, ()> {
        let mut parts = s.split(' ');
        let mut time = || {
            parts
                .next()
                .and_then(|p| p.parse::<Timestamp>().ok())
                .ok_or(())
        };
        let (start, end, listed_at) = (time()?, time()?, time()?);
        let had_commits = match parts.next() {
            Some("0") => false,
            Some("1") => true,
            _ => return Err(()),
        };
        if parts.next().is_some() || start >= end {
            return Err(());
        }
        Ok(Self {
            start,
            end,
            listed_at,
            had_commits,
        })
    }
}

/// Result of listing the commits on one default branch.
type BranchListing = std::result::Result<Fetched<Vec<CommitRecord>>, ApiError>;

/// One listing to start early: its range, the repository as cached, and
/// where its result goes.
type EarlyJob = (Period, Repository, tokio::sync::oneshot::Sender<BranchListing>);

/// A listing started early: the repository as cached, and its result.
type StartedListing = (Repository, tokio::sync::oneshot::Receiver<BranchListing>);

/// Default branch listings started before the repository list arrives, for
/// the repositories of cached pull requests of each range, and those of
/// cached commits that the cache relates to the subject (see
/// [`EarlyListings::plan`]). Which repositories are listed is still decided
/// as without them,
/// by the repository list, commit search and pull requests. A listing
/// started early only stands in for the listing of the same range,
/// repository, owner and name; any other is dropped, result and error alike,
/// so a repository that is gone or no longer pushed to is not reported.
#[derive(Default)]
struct EarlyListings {
    started: RefCell<HashMap<(Period, String), StartedListing>>,
}

impl EarlyListings {
    /// The listings to start early for `ranges`, from the cache.
    ///
    /// Cached commits alone do not relate a repository to the subject:
    /// commit search also finds them in repositories that are never listed,
    /// such as copies. Those of cached commits are listed early only when
    /// the cache shows the subject owns the repository, can push to it, or
    /// has pull requests or issues in it.
    fn plan(
        sh: &Shared<'_, '_>,
        ranges: &[Period],
        cached_prs: &[CachedPr],
        cached_issue_repos: &HashSet<String>,
        known_repos: &HashMap<String, Repository>,
    ) -> Result<(Self, Vec<EarlyJob>)> {
        let (subject, opts) = (sh.subject, sh.opts);
        let pr_repo_ids: HashSet<&String> = cached_prs.iter().map(|(id, _, _)| id).collect();
        let related = |r: &Repository| {
            r.owner.eq_ignore_ascii_case(&subject.login)
                || (opts.subject_is_viewer
                    && matches!(
                        r.viewer_permission.as_deref(),
                        Some("ADMIN" | "MAINTAIN" | "WRITE")
                    ))
                || pr_repo_ids.contains(&r.id)
                || cached_issue_repos.contains(&r.id)
        };
        let early = Self::default();
        let mut jobs = Vec::new();
        for range in ranges {
            let cached = sh.store.borrow().commits_in(&subject.login, *range)?;
            let of_commits = cached
                .iter()
                .filter_map(|c| known_repos.get(&c.repository_id))
                .filter(|r| related(r));
            let of_prs =
                cached_pr_repo_ids(cached_prs, *range).filter_map(|id| known_repos.get(id));
            let repos: BTreeMap<&String, &Repository> =
                of_commits.chain(of_prs).map(|r| (&r.id, r)).collect();
            let repos = repos.into_values().cloned();
            for repo in listable(repos, opts) {
                if ListedBefore::load(sh, &repo.id, *range)?.is_some() {
                    continue;
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                early
                    .started
                    .borrow_mut()
                    .insert((*range, repo.id.clone()), (repo.clone(), rx));
                jobs.push((*range, repo, tx));
            }
        }
        Ok((early, jobs))
    }

    /// The listing started early for `repo` in `range`, if any.
    fn take(
        &self,
        range: Period,
        repo: &Repository,
    ) -> Option<tokio::sync::oneshot::Receiver<BranchListing>> {
        let (started, rx) = self.started.borrow_mut().remove(&(range, repo.id.clone()))?;
        (started.owner == repo.owner && started.name == repo.name).then_some(rx)
    }
}

/// Runs the listings of `jobs`, up to the sync's concurrency at a time.
/// A listing no longer wanted is not started.
async fn list_early(sh: &Shared<'_, '_>, jobs: Vec<EarlyJob>) {
    let (client, subject) = (sh.client, sh.subject);
    futures::stream::iter(jobs.into_iter().map(|(range, repo, tx)| async move {
        if tx.is_closed() {
            return;
        }
        let res = client
            .default_branch_commits(&repo, &subject.login, range)
            .await;
        drop(tx.send(res));
    }))
    .buffer_unordered(sh.opts.concurrency.clamp(1, 16))
    .collect::<()>()
    .await;
}

#[cfg(test)]
mod listed_before_tests {
    use super::*;

    fn at(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn listing() -> ListedBefore {
        ListedBefore {
            start: at("2024-03-04T00:00:00Z"),
            end: at("2024-03-11T00:00:00Z"),
            listed_at: at("2024-03-10T12:00:00Z"),
            had_commits: true,
        }
    }

    const OVERLAP: SignedDuration = SignedDuration::from_hours(72);

    #[test]
    fn reads_back_what_it_stores() {
        let l = listing();
        assert_eq!(l.to_string().parse::<ListedBefore>(), Ok(l));
        let none = ListedBefore {
            had_commits: false,
            ..l
        };
        assert_eq!(none.to_string().parse::<ListedBefore>(), Ok(none));
    }

    #[test]
    fn unreadable_values_are_not_used() {
        for value in [
            "",
            "2024-03-04T00:00:00Z 2024-03-11T00:00:00Z 2024-03-11T12:00:00Z",
            "2024-03-04T00:00:00Z 2024-03-11T00:00:00Z 2024-03-11T12:00:00Z 2",
            "2024-03-04T00:00:00Z 2024-03-11T00:00:00Z 2024-03-11T12:00:00Z 1 x",
            "2024-03-11T00:00:00Z 2024-03-04T00:00:00Z 2024-03-11T12:00:00Z 1",
            "page 3 of 7 1",
        ] {
            assert!(value.parse::<ListedBefore>().is_err(), "{value}");
        }
    }

    #[test]
    fn nothing_is_left_when_the_listing_covers_the_range() {
        let range = Period {
            start: at("2024-03-05T00:00:00Z"),
            end: at("2024-03-11T00:00:00Z"),
        };
        let pushed = Some(at("2024-03-12T00:00:00Z"));
        assert_eq!(listing().left_to_list(range, pushed, OVERLAP), None);
    }

    #[test]
    fn the_rest_of_a_longer_range_is_listed_from_the_overlap() {
        let range = Period {
            start: at("2024-03-04T00:00:00Z"),
            end: at("2024-03-13T00:00:00Z"),
        };
        let rest = Period {
            start: at("2024-03-08T00:00:00Z"),
            end: range.end,
        };
        for pushed in [
            Some(at("2024-03-10T12:00:01Z")),
            Some(at("2024-03-10T11:00:00Z")),
            None,
        ] {
            assert_eq!(listing().left_to_list(range, pushed, OVERLAP), Some(rest));
        }
        let short = Period {
            start: at("2024-03-09T00:00:00Z"),
            end: range.end,
        };
        assert_eq!(listing().left_to_list(short, None, OVERLAP), Some(short));
    }

    #[test]
    fn a_repository_not_pushed_to_since_the_listing_is_not_listed_again() {
        let range = Period {
            start: at("2024-03-04T00:00:00Z"),
            end: at("2024-03-13T00:00:00Z"),
        };
        let pushed = Some(at("2024-03-10T10:59:59Z"));
        assert_eq!(listing().left_to_list(range, pushed, OVERLAP), None);
    }

    #[test]
    fn a_listing_of_a_past_period_counts_pushes_since_its_end() {
        let ended_before_it_started = ListedBefore {
            listed_at: at("2024-03-20T12:00:00Z"),
            ..listing()
        };
        let range = Period {
            start: at("2024-03-04T00:00:00Z"),
            end: at("2024-03-13T00:00:00Z"),
        };
        let rest = Period {
            start: at("2024-03-08T00:00:00Z"),
            end: range.end,
        };
        let left =
            |pushed: &str| ended_before_it_started.left_to_list(range, Some(at(pushed)), OVERLAP);
        assert_eq!(left("2024-03-10T22:59:59Z"), None);
        assert_eq!(left("2024-03-10T23:00:00Z"), Some(rest));
        assert_eq!(left("2024-03-11T09:00:00Z"), Some(rest));
    }
}
