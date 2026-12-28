//! Behavior of the cache database as seen by the rest of the application.

use std::collections::HashSet;

use ghusage_core::coverage::{CoverageRecord, CoverageStatus, DataKind};
use ghusage_core::model::{
    ActivityEvent, Actor, ActorKind, CheckOutcome, Collection, EventId, EventMeta, EventType,
    Issue, PrState, PullRequest, Repository, ReviewThread, Source, Subject, Visibility,
};
use ghusage_core::time::Period;
use ghusage_storage::{PrCommitLink, PrSnapshot, StorageError, Store, SyncLock, WriteBatch};
use jiff::{SignedDuration, Timestamp};

fn t(day: u32, hour: u32) -> Timestamp {
    format!("2026-03-{day:02}T{hour:02}:00:00Z")
        .parse()
        .unwrap()
}

fn user(login: &str) -> Actor {
    Actor::new(Some(format!("U_{login}")), Some(login.into()), Some("User"))
}

fn subject(login: &str) -> Subject {
    Subject {
        id: Some(format!("U_{login}")),
        login: login.into(),
    }
}

fn repo(id: &str, owner: &str, name: &str) -> Repository {
    Repository {
        id: id.into(),
        owner: owner.into(),
        name: name.into(),
        owner_kind: ActorKind::User,
        visibility: Visibility::Public,
        is_fork: false,
        viewer_permission: Some("ADMIN".into()),
        accessible: true,
        url: Some(format!("https://github.com/{owner}/{name}")),
    }
}

fn pr(id: &str, repo_id: &str, number: u64) -> PullRequest {
    PullRequest {
        id: id.into(),
        repository_id: repo_id.into(),
        number,
        title: format!("Change {number}"),
        url: format!("https://github.com/o/r/pull/{number}"),
        author: user("alice"),
        state: PrState::Open,
        is_draft: false,
        created_at: t(1, 9),
        updated_at: Some(t(2, 9)),
        closed_at: None,
        merged_at: None,
        merged_by: None,
        head_sha: Some("abc".into()),
        latest_ci: None,
        coverage: CoverageStatus::Complete,
        synced_at: Some(t(3, 0)),
    }
}

fn event(
    id: EventId,
    ty: EventType,
    repo_id: &str,
    pr: Option<&str>,
    at: Timestamp,
) -> ActivityEvent {
    ActivityEvent {
        event_id: id.clone(),
        event_type: ty,
        actor: user("alice"),
        repository_id: repo_id.into(),
        entity_id: id.0,
        parent_pr_id: pr.map(Into::into),
        occurred_at: at,
        observed_at: t(10, 0),
        source: Source::Graphql,
        url: None,
        meta: EventMeta::default(),
        coverage: CoverageStatus::Complete,
    }
}

fn commit_event(repo_id: &str, sha: &str, at: Timestamp) -> ActivityEvent {
    let mut e = event(
        EventId::commit(repo_id, sha),
        EventType::CommitAuthored,
        repo_id,
        None,
        at,
    );
    e.entity_id = sha.into();
    e.meta.set_sha(Some(sha.into()));
    e.source = Source::Search;
    e
}

fn pr_commit_event(pr_id: &str, repo_id: &str, sha: &str, at: Timestamp) -> ActivityEvent {
    let mut e = event(
        EventId::pr_commit(pr_id, sha),
        EventType::PrCommit,
        repo_id,
        Some(pr_id),
        at,
    );
    e.entity_id = sha.into();
    e.meta.set_sha(Some(sha.into()));
    e.meta.set_time_basis(Some("commit_date".into()));
    e
}

fn comment_event(pr_id: &str, comment: &str, at: Timestamp) -> ActivityEvent {
    event(
        EventId::comment(comment),
        EventType::ConversationComment,
        "R1",
        Some(pr_id),
        at,
    )
}

fn thread(id: &str, pr_id: &str) -> ReviewThread {
    ReviewThread {
        id: id.into(),
        pr_id: pr_id.into(),
        is_resolved: false,
        is_outdated: false,
        resolved_by: None,
        path: Some("src/main.rs".into()),
        comment_count: 1,
        first_comment_author: Some(user("bob")),
    }
}

fn base_batch() -> WriteBatch {
    let mut review = event(
        EventId::review("RV1"),
        EventType::ReviewSubmitted,
        "R1",
        Some("PR1"),
        t(2, 12),
    );
    review.meta.review_state = Some(ghusage_core::model::ReviewState::Approved);
    WriteBatch {
        account: "alice".into(),
        repositories: vec![repo("R1", "alice", "tool"), repo("R2", "acme", "lib")],
        pull_requests: vec![pr("PR1", "R1", 1)],
        issues: vec![Issue {
            id: "I1".into(),
            repository_id: "R2".into(),
            number: 7,
            title: "Bug".into(),
            url: "https://github.com/acme/lib/issues/7".into(),
            author: user("alice"),
            is_open: true,
            created_at: t(1, 8),
            closed_at: None,
        }],
        threads: vec![thread("TH1", "PR1")],
        events: vec![
            commit_event("R1", "aaa111", t(1, 10)),
            event(
                EventId::pr_created("PR1"),
                EventType::PrOpened,
                "R1",
                Some("PR1"),
                t(1, 9),
            ),
            review,
            comment_event("PR1", "C1", t(2, 13)),
            event(
                EventId::issue_created("I1"),
                EventType::IssueOpened,
                "R2",
                None,
                t(1, 8),
            ),
        ],
        pr_commits: vec![],
        pr_snapshots: vec![],
        coverage: vec![CoverageRecord {
            kind: DataKind::Commits,
            start: t(1, 0),
            end: t(8, 0),
            status: CoverageStatus::Complete,
            scope: "commit search".into(),
            description: "commit search".into(),
            reason: None,
            recorded_at: t(10, 0),
        }],
        cursors: vec![("commits".into(), "cursor-1".into())],
        ..Default::default()
    }
}

fn store_with_base() -> Store {
    let mut s = Store::open_in_memory().unwrap();
    s.apply(&base_batch()).unwrap();
    s
}

fn alice_dataset(s: &Store) -> ghusage_core::metrics::Dataset {
    s.load_dataset(&subject("alice"), true, None).unwrap()
}

fn event_by_id<'a>(ds: &'a ghusage_core::metrics::Dataset, id: &EventId) -> &'a ActivityEvent {
    ds.events
        .iter()
        .find(|e| &e.event_id == id)
        .unwrap_or_else(|| panic!("event {id} not loaded"))
}

#[test]
fn viewed_only_pull_request_keeps_detail_events_out_of_account_activity() {
    let mut store = store_with_base();
    let viewed_event = comment_event("PR1", "C_VIEWED", t(4, 0));
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            repositories: vec![repo("R1", "o", "r")],
            pull_requests: vec![pr("PR1", "R1", 1)],
            events: vec![viewed_event.clone()],
            viewed_pull_requests: vec!["PR1".into()],
            ..Default::default()
        })
        .unwrap();

    assert!(
        store
            .pull_request_ids("alice", false)
            .unwrap()
            .contains("PR1")
    );
    assert!(
        !store
            .pull_request_ids("alice", true)
            .unwrap()
            .contains("PR1")
    );
    let activity = store.load_dataset(&subject("alice"), true, None).unwrap();
    assert!(
        !activity
            .events
            .iter()
            .any(|e| e.event_id == viewed_event.event_id)
    );
    let detail = store
        .load_pr_dataset(&subject("alice"), true, "PR1")
        .unwrap();
    assert!(
        detail
            .events
            .iter()
            .any(|e| e.event_id == viewed_event.event_id)
    );
}

#[test]
fn viewing_unrelated_pull_request_does_not_change_account_dataset() {
    let mut store = store_with_base();
    let before = alice_dataset(&store);
    let mut viewed = comment_event("PR2", "C_VIEWED", t(4, 0));
    viewed.actor = user("bob");
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            repositories: vec![repo("R3", "bob", "unrelated")],
            pull_requests: vec![{
                let mut p = pr("PR2", "R3", 2);
                p.author = user("bob");
                p
            }],
            events: vec![viewed.clone()],
            viewed_pull_requests: vec!["PR2".into()],
            ..Default::default()
        })
        .unwrap();

    let after = alice_dataset(&store);
    assert_eq!(after.repositories, before.repositories);
    assert_eq!(after.pull_requests, before.pull_requests);
    assert_eq!(after.issues, before.issues);
    assert_eq!(after.threads, before.threads);
    assert_eq!(after.events, before.events);
    assert_eq!(after.coverage, before.coverage);
    assert_eq!(after.commit_stats, before.commit_stats);
    assert_eq!(after.pr_diffs, before.pr_diffs);
    let detail = store
        .load_pr_dataset(&subject("alice"), true, "PR2")
        .unwrap();
    assert!(detail.events.iter().any(|e| e.event_id == viewed.event_id));
    assert!(
        store
            .pull_request_ids("alice", true)
            .unwrap()
            .contains("PR2")
    );

    // Refreshes are idempotent and retain the offline detail cache.
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            repositories: vec![repo("R3", "bob", "unrelated")],
            pull_requests: vec![{
                let mut p = pr("PR2", "R3", 2);
                p.author = user("bob");
                p
            }],
            events: vec![viewed],
            viewed_pull_requests: vec!["PR2".into()],
            ..Default::default()
        })
        .unwrap();
    let after_refresh = alice_dataset(&store);
    assert_eq!(after_refresh.repositories, before.repositories);
    assert_eq!(after_refresh.pull_requests, before.pull_requests);
    assert_eq!(after_refresh.events, before.events);

    // A later normal sync proves participation and promotes the relationship.
    let mut participated = comment_event("PR2", "C_ALICE", t(5, 0));
    participated.actor = user("alice");
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            repositories: vec![repo("R3", "bob", "unrelated")],
            pull_requests: vec![{
                let mut p = pr("PR2", "R3", 2);
                p.author = user("bob");
                p
            }],
            events: vec![participated.clone()],
            ..Default::default()
        })
        .unwrap();
    assert!(
        store
            .pull_request_ids("alice", false)
            .unwrap()
            .contains("PR2")
    );
    assert!(
        !store
            .pull_request_ids("alice", true)
            .unwrap()
            .contains("PR2")
    );
    assert!(
        alice_dataset(&store)
            .events
            .iter()
            .any(|e| e.event_id == participated.event_id)
    );

    // A stale view after normal participation cannot demote it again.
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            pull_requests: vec![{
                let mut p = pr("PR2", "R3", 2);
                p.author = user("bob");
                p
            }],
            viewed_pull_requests: vec!["PR2".into()],
            ..Default::default()
        })
        .unwrap();
    assert!(
        store
            .pull_request_ids("alice", false)
            .unwrap()
            .contains("PR2")
    );
}

#[test]
fn viewing_shared_pull_request_does_not_overwrite_another_accounts_activity() {
    let mut store = Store::open_in_memory().unwrap();
    let mut bob = base_batch();
    bob.account = "bob".into();
    for p in &mut bob.pull_requests {
        p.author = user("bob");
    }
    for e in &mut bob.events {
        e.actor = user("bob");
    }
    store.apply(&bob).unwrap();
    let before = store.load_dataset(&subject("bob"), false, None).unwrap();

    let mut stale_event = comment_event("PR1", "C1", t(1, 0));
    stale_event.actor = user("alice");
    let mut stale_pr = pr("PR1", "R1", 1);
    stale_pr.author = user("bob");
    stale_pr.title = "stale response".into();
    stale_pr.state = PrState::Closed;
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            repositories: vec![repo("R1", "other-owner", "renamed")],
            pull_requests: vec![stale_pr],
            events: vec![stale_event],
            pr_snapshots: vec![PrSnapshot {
                pr_id: "PR1".into(),
                observed_at: t(10, 0),
                complete_collections: Collection::ALL.to_vec(),
                present: HashSet::new(),
                present_threads: HashSet::new(),
            }],
            viewed_pull_requests: vec!["PR1".into()],
            ..Default::default()
        })
        .unwrap();

    let after = store.load_dataset(&subject("bob"), false, None).unwrap();
    assert_eq!(
        after.pull_requests["PR1"].title,
        before.pull_requests["PR1"].title
    );
    assert_eq!(
        after.pull_requests["PR1"].state,
        before.pull_requests["PR1"].state
    );
    assert_eq!(after.events, before.events);
    assert_eq!(after.repositories, before.repositories);
    assert!(
        store
            .pull_request_ids("bob", false)
            .unwrap()
            .contains("PR1")
    );
    assert!(
        !store
            .pull_request_ids("alice", false)
            .unwrap()
            .contains("PR1")
    );
}

// ---------------------------------------------------------------------------
// Writing

#[test]
fn stored_data_reads_back_unchanged() {
    let s = store_with_base();
    let ds = alice_dataset(&s);
    let b = base_batch();
    assert_eq!(ds.repositories.len(), 2);
    assert_eq!(ds.repositories["R1"], b.repositories[0]);
    assert_eq!(ds.pull_requests["PR1"], b.pull_requests[0]);
    assert_eq!(ds.issues["I1"], b.issues[0]);
    assert_eq!(ds.threads["TH1"], b.threads[0]);
    assert_eq!(ds.coverage, b.coverage);
    assert_eq!(ds.events.len(), b.events.len());
    for e in &b.events {
        assert_eq!(event_by_id(&ds, &e.event_id), e);
    }
    assert_eq!(
        s.cursor("alice", "commits").unwrap().as_deref(),
        Some("cursor-1")
    );
    assert_eq!(
        s.cursor("ALICE", "commits").unwrap().as_deref(),
        Some("cursor-1")
    );
    assert_eq!(s.cursor("alice", "missing").unwrap(), None);
    assert_eq!(s.integrity_check().unwrap(), Vec::<String>::new());
}

#[test]
fn cursors_are_removed_by_key_prefix_for_one_account() {
    let mut s = Store::open_in_memory().unwrap();
    let cursors = |keys: &[&str]| -> Vec<(String, String)> {
        keys.iter().map(|k| ((*k).into(), "v".into())).collect()
    };
    for account in ["alice", "bob"] {
        s.apply(&WriteBatch {
            account: account.into(),
            cursors: cursors(&["list:a:R1", "list:a:R2", "list:b:R1", "list_a"]),
            ..Default::default()
        })
        .unwrap();
    }
    s.apply(&WriteBatch {
        account: "alice".into(),
        removed_cursor_prefixes: vec!["list:a:".into()],
        cursors: cursors(&["list:a:R3"]),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(s.cursor("alice", "list:a:R1").unwrap(), None);
    assert_eq!(s.cursor("alice", "list:a:R2").unwrap(), None);
    assert!(s.cursor("alice", "list:a:R3").unwrap().is_some());
    assert!(s.cursor("alice", "list:b:R1").unwrap().is_some());
    assert!(s.cursor("alice", "list_a").unwrap().is_some());
    assert!(s.cursor("bob", "list:a:R1").unwrap().is_some());
}

#[test]
fn sub_second_timestamps_round_trip_exactly() {
    let mut s = store_with_base();
    let precise = t(4, 1) + SignedDuration::from_nanos(123_456_789);
    let mut e = commit_event("R1", "bbb222", precise);
    e.meta
        .set_author_date(Some(precise - SignedDuration::from_millis(1500)));
    e.observed_at = precise;
    let mut b = WriteBatch {
        account: "alice".into(),
        ..Default::default()
    };
    b.events.push(e.clone());
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(event_by_id(&ds, &e.event_id), &e);
}

#[test]
fn reapplying_the_same_batch_changes_nothing() {
    let mut s = store_with_base();
    let before = s.stats().unwrap();
    let ds_before = alice_dataset(&s);
    s.apply(&base_batch()).unwrap();
    s.apply(&base_batch()).unwrap();
    let after = s.stats().unwrap();
    assert_eq!(
        (
            before.repositories,
            before.pull_requests,
            before.issues,
            before.events,
            before.accounts
        ),
        (
            after.repositories,
            after.pull_requests,
            after.issues,
            after.events,
            after.accounts
        )
    );
    let ds_after = alice_dataset(&s);
    assert_eq!(ds_before.events, ds_after.events);
    assert_eq!(ds_before.coverage, ds_after.coverage);
    assert_eq!(ds_after.coverage.len(), 1);
}

#[test]
fn same_commit_from_two_sources_is_stored_once() {
    let mut s = store_with_base();
    // The same commit observed through pull request data instead of search.
    let mut again = commit_event("R1", "AAA111", t(1, 10));
    again.source = Source::Graphql;
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![again],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    let commits = ds
        .events
        .iter()
        .filter(|e| e.event_type == EventType::CommitAuthored)
        .count();
    assert_eq!(commits, 1);
}

#[test]
fn same_sha_in_two_repositories_is_two_commits() {
    let mut s = store_with_base();
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![
            commit_event("R1", "ccc333", t(3, 1)),
            commit_event("R2", "ccc333", t(3, 1)),
        ],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    let n = ds
        .events
        .iter()
        .filter(|e| e.meta.sha() == Some("ccc333"))
        .count();
    assert_eq!(n, 2);
}

/// Applies `batches` in order to a new store and returns alice's dataset.
fn dataset_after(batches: &[WriteBatch]) -> ghusage_core::metrics::Dataset {
    let mut s = store_with_base();
    for b in batches {
        s.apply(b).unwrap();
    }
    alice_dataset(&s)
}

#[test]
fn commit_found_on_a_branch_and_in_a_pull_request_is_stored_the_same_in_either_order() {
    for source in [Source::Search, Source::Rest] {
        let mut global = commit_event("R1", "fff666", t(3, 4));
        global.source = source;
        global.url = Some("https://github.com/alice/tool/commit/fff666".into());
        global
            .meta
            .set_message_headline(Some("Describe the change in a long first line".into()));
        // The copy made from the pull request's commit list.
        let mut from_pr = commit_event("R1", "fff666", t(3, 4));
        from_pr.url = Some("https://github.com/alice/tool/pull/1/commits/fff666".into());
        from_pr
            .meta
            .set_message_headline(Some("Describe the change in a…".into()));
        from_pr.source = Source::Graphql;
        let batch = |e: &ActivityEvent| WriteBatch {
            account: "alice".into(),
            events: vec![e.clone()],
            ..Default::default()
        };
        let id = EventId::commit("R1", "fff666");
        let global_first = dataset_after(&[batch(&global), batch(&from_pr)]);
        let pr_first = dataset_after(&[batch(&from_pr), batch(&global)]);
        assert_eq!(event_by_id(&global_first, &id), event_by_id(&pr_first, &id));
        assert_eq!(event_by_id(&pr_first, &id), &global, "{source:?}");
    }
}

#[test]
fn unknown_permission_does_not_replace_a_known_one_in_either_order() {
    let known = repo("R1", "alice", "tool");
    let unknown = Repository {
        viewer_permission: None,
        ..known.clone()
    };
    let batch = |r: &Repository| WriteBatch {
        account: "alice".into(),
        repositories: vec![r.clone()],
        ..Default::default()
    };
    let known_first = dataset_after(&[batch(&known), batch(&unknown)]);
    let unknown_first = dataset_after(&[batch(&unknown), batch(&known)]);
    assert_eq!(known_first.repositories["R1"], known);
    assert_eq!(unknown_first.repositories["R1"], known);
}

/// alice's commits in copier/tool (R3) and copier/lib (R4), and bob's copy
/// of one of them.
fn store_with_copies() -> Store {
    let mut s = store_with_base();
    let mut listed = commit_event("R3", "DDD444", t(3, 2));
    listed.source = Source::Rest;
    // A commit known through a pull request (same event type, no parent).
    let mut from_pr = commit_event("R3", "eee555", t(3, 3));
    from_pr.source = Source::Graphql;
    s.apply(&WriteBatch {
        account: "alice".into(),
        repositories: vec![repo("R3", "copier", "tool"), repo("R4", "copier", "lib")],
        events: vec![
            commit_event("R1", "ccc333", t(3, 1)),
            commit_event("R3", "ccc333", t(3, 1)),
            listed,
            from_pr,
            commit_event("R3", "fff666", t(6, 0)),
            commit_event("R4", "ggg777", t(3, 4)),
        ],
        ..Default::default()
    })
    .unwrap();
    s.apply(&WriteBatch {
        account: "bob".into(),
        repositories: vec![repo("R3", "copier", "tool")],
        events: vec![commit_event("R3", "ccc333", t(3, 1))],
        ..Default::default()
    })
    .unwrap();
    s
}

#[test]
fn commits_in_a_period_list_repository_sha_and_source() {
    let s = store_with_copies();
    let period = Period::new(t(3, 0), t(5, 0)).unwrap();
    let mut got: Vec<(String, String, Source)> = s
        .commits_in("alice", period)
        .unwrap()
        .into_iter()
        .map(|c| (c.repository_id, c.sha, c.source))
        .collect();
    got.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    let want = |r: &str, sha: &str, src: Source| (r.to_owned(), sha.to_owned(), src);
    // Lower-case SHAs; nothing before or after the period, nothing of
    // pull request commit links.
    assert_eq!(
        got,
        vec![
            want("R1", "ccc333", Source::Search),
            want("R3", "ccc333", Source::Search),
            want("R3", "ddd444", Source::Rest),
            want("R3", "eee555", Source::Graphql),
            want("R4", "ggg777", Source::Search),
        ]
    );
    assert_eq!(s.commits_in("nobody", period).unwrap(), vec![]);
}

#[test]
fn listed_commits_are_removed_from_one_account_only() {
    let mut s = store_with_copies();
    let commits_of = |s: &Store, repo_id: &str| -> Vec<String> {
        let mut v: Vec<String> = alice_dataset(s)
            .events
            .iter()
            .filter(|e| e.repository_id == repo_id && e.event_type == EventType::CommitAuthored)
            .map(|e| e.entity_id.to_ascii_lowercase())
            .collect();
        v.sort();
        v
    };
    let pair = |r: &str, sha: &str| (r.to_owned(), sha.to_owned());

    // Commits found by search and listing go; one known through a pull
    // request stays, and so does the same SHA in another repository.
    let removed = s
        .remove_listed_commits(
            "alice",
            &[
                pair("R3", "ccc333"),
                pair("R3", "DDD444"),
                pair("R3", "eee555"),
            ],
        )
        .unwrap();
    assert_eq!(removed, 2);
    assert_eq!(commits_of(&s, "R3"), vec!["eee555", "fff666"]);
    assert_eq!(commits_of(&s, "R1"), vec!["aaa111", "ccc333"]);
    assert!(alice_dataset(&s).repositories.contains_key("R3"));
    // Another account keeps its link to the same commit.
    let bob = s.load_dataset(&subject("bob"), false, None).unwrap();
    assert_eq!(bob.events.len(), 1);
    assert!(bob.repositories.contains_key("R3"));

    // A repository left with nothing of the account leaves the account.
    assert_eq!(
        s.remove_listed_commits("alice", &[pair("R4", "ggg777")])
            .unwrap(),
        1
    );
    assert!(!alice_dataset(&s).repositories.contains_key("R4"));
    // Removing again, or a commit that was never stored, changes nothing.
    assert_eq!(
        s.remove_listed_commits("alice", &[pair("R4", "ggg777"), pair("R2", "hhh888")])
            .unwrap(),
        0
    );
    // A repository with an issue of the account stays.
    let ds = alice_dataset(&s);
    assert!(ds.repositories.contains_key("R2"));
    assert!(ds.issues.contains_key("I1"));
}

#[test]
fn renamed_repository_keeps_its_id_and_data() {
    let mut s = store_with_base();
    let b = WriteBatch {
        account: "alice".into(),
        repositories: vec![repo("R1", "alice-org", "tool-renamed")],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(ds.repositories.len(), 2);
    assert_eq!(ds.repositories["R1"].full_name(), "alice-org/tool-renamed");
    assert_eq!(
        s.find_pr("ALICE-ORG", "Tool-Renamed", 1)
            .unwrap()
            .as_deref(),
        Some("PR1")
    );
    assert_eq!(s.find_pr("alice", "tool", 1).unwrap(), None);
    assert_eq!(ds.pull_requests["PR1"].repository_id, "R1");
}

#[test]
fn pull_request_found_case_insensitively() {
    let s = store_with_base();
    assert_eq!(
        s.find_pr("Alice", "TOOL", 1).unwrap().as_deref(),
        Some("PR1")
    );
    assert_eq!(s.find_pr("alice", "tool", 2).unwrap(), None);
}

#[test]
fn later_merge_updates_the_pull_request() {
    let mut s = store_with_base();
    let mut merged = pr("PR1", "R1", 1);
    merged.state = PrState::Merged;
    merged.merged_at = Some(t(5, 0));
    merged.merged_by = Some(user("bob"));
    let b = WriteBatch {
        account: "alice".into(),
        pull_requests: vec![merged.clone()],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert_eq!(alice_dataset(&s).pull_requests["PR1"], merged);
    let states = s.pr_sync_states().unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].pr_id, "PR1");
    assert_eq!(states[0].updated_at, merged.updated_at);
    assert_eq!(states[0].synced_at, merged.synced_at);
}

#[test]
fn repository_can_be_marked_inaccessible_keeping_its_data() {
    let mut s = store_with_base();
    assert!(s.set_repository_accessible("ALICE", "Tool", false).unwrap());
    assert!(
        !s.set_repository_accessible("nobody", "none", false)
            .unwrap()
    );
    let ds = alice_dataset(&s);
    assert!(!ds.repositories["R1"].accessible);
    assert!(ds.pull_requests.contains_key("PR1"));
    assert!(ds.events.iter().any(|e| e.repository_id == "R1"));
}

// ---------------------------------------------------------------------------
// Removal observations

fn snapshot(pr_id: &str, at: Timestamp, colls: &[Collection], present: &[EventId]) -> PrSnapshot {
    PrSnapshot {
        pr_id: pr_id.into(),
        observed_at: at,
        complete_collections: colls.to_vec(),
        present: present.iter().cloned().collect(),
        present_threads: HashSet::new(),
    }
}

#[test]
fn comment_missing_from_complete_resync_is_marked_removed_then_restored() {
    let mut s = store_with_base();
    let c1 = EventId::comment("C1");
    let review = EventId::review("RV1");

    // Comments fetched completely, C1 absent: marked removed. Reviews were not
    // fetched completely, so the review is untouched.
    let b = WriteBatch {
        account: "alice".into(),
        pr_snapshots: vec![snapshot("PR1", t(11, 0), &[Collection::Comments], &[])],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(
        event_by_id(&ds, &c1).meta.removed_observed_at,
        Some(t(11, 0))
    );
    assert!(!event_by_id(&ds, &review).is_removed());

    // A later resync still missing it keeps the earliest observation.
    let b = WriteBatch {
        account: "alice".into(),
        pr_snapshots: vec![snapshot("PR1", t(12, 0), &[Collection::Comments], &[])],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(
        event_by_id(&ds, &c1).meta.removed_observed_at,
        Some(t(11, 0))
    );

    // Re-upserting the event without a complete resync does not clear it.
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![comment_event("PR1", "C1", t(2, 13))],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert!(event_by_id(&alice_dataset(&s), &c1).is_removed());

    // When it is seen again in a complete resync, the mark is cleared.
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![comment_event("PR1", "C1", t(2, 13))],
        pr_snapshots: vec![snapshot(
            "PR1",
            t(13, 0),
            &[Collection::Comments],
            std::slice::from_ref(&c1),
        )],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert!(!event_by_id(&alice_dataset(&s), &c1).is_removed());
}

fn check_run_event(node: &str, sha: &str, outcome: CheckOutcome, at: Timestamp) -> ActivityEvent {
    let mut e = event(
        EventId::check_run(node),
        EventType::CheckRun,
        "R1",
        Some("PR1"),
        at,
    );
    e.entity_id = node.into();
    e.actor = Actor::new(
        Some("A_actions".into()),
        Some("github-actions".into()),
        Some("Bot"),
    );
    e.meta.set_sha(Some(sha.into()));
    e.meta.set_check_name(Some("build".into()));
    e.meta.check_outcome = Some(outcome);
    e
}

/// A resync of PR1 whose head commit is `head`, with the checks of that
/// head fetched completely.
fn checks_resync(head: &str, at: Timestamp, runs: Vec<ActivityEvent>) -> WriteBatch {
    let mut p = pr("PR1", "R1", 1);
    p.head_sha = Some(head.into());
    let present: Vec<EventId> = runs.iter().map(|e| e.event_id.clone()).collect();
    WriteBatch {
        account: "alice".into(),
        pull_requests: vec![p],
        events: runs,
        pr_snapshots: vec![snapshot("PR1", at, &[Collection::Checks], &present)],
        ..Default::default()
    }
}

fn ci_counts(s: &Store) -> ghusage_core::metrics::CiCounts {
    let opts = ghusage_core::metrics::Options {
        period: Period::new(t(1, 0), t(20, 0)).unwrap(),
        zone: ghusage_core::time::Zone::utc(),
        filter: ghusage_core::metrics::Filter::default(),
        commit_basis: ghusage_core::metrics::CommitDateBasis::default(),
    };
    ghusage_core::metrics::summary(&alice_dataset(s), &opts).ci
}

#[test]
fn checks_of_an_older_head_survive_a_resync_with_a_new_head() {
    let mut s = store_with_base();
    let failed = EventId::check_run("CR_A");
    s.apply(&checks_resync(
        "aaa",
        t(10, 0),
        vec![check_run_event(
            "CR_A",
            "aaa",
            CheckOutcome::Failure,
            t(2, 10),
        )],
    ))
    .unwrap();
    assert_eq!(ci_counts(&s).failed, 1);

    // A new head was pushed; its checks are fetched completely, but they
    // only cover the new head: the failure on the old head still happened.
    s.apply(&checks_resync(
        "BBB",
        t(11, 0),
        vec![check_run_event(
            "CR_B",
            "bbb",
            CheckOutcome::Success,
            t(3, 10),
        )],
    ))
    .unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(event_by_id(&ds, &failed).meta.removed_observed_at, None);
    let ci = ci_counts(&s);
    assert_eq!(ci.failed, 1);
    assert_eq!(ci.passed, 1);
}

#[test]
fn check_run_missing_from_a_resync_of_the_same_head_is_marked_removed() {
    let mut s = store_with_base();
    let gone = EventId::check_run("CR_1");
    s.apply(&checks_resync(
        "aaa",
        t(10, 0),
        vec![
            check_run_event("CR_1", "aaa", CheckOutcome::Failure, t(2, 10)),
            check_run_event("CR_2", "aaa", CheckOutcome::Success, t(2, 11)),
        ],
    ))
    .unwrap();
    assert_eq!(ci_counts(&s).failed, 1);

    // The same head, fetched completely again, no longer has CR_1.
    s.apply(&checks_resync(
        "AAA",
        t(11, 0),
        vec![check_run_event(
            "CR_2",
            "aaa",
            CheckOutcome::Success,
            t(2, 11),
        )],
    ))
    .unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(
        event_by_id(&ds, &gone).meta.removed_observed_at,
        Some(t(11, 0))
    );
    assert!(!event_by_id(&ds, &EventId::check_run("CR_2")).is_removed());
    let ci = ci_counts(&s);
    assert_eq!(ci.failed, 0);
    assert_eq!(ci.passed, 1);
}

#[test]
fn review_thread_missing_from_complete_resync_is_deleted() {
    let mut s = store_with_base();
    let mut b = WriteBatch {
        account: "alice".into(),
        threads: vec![thread("TH2", "PR1")],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert_eq!(alice_dataset(&s).threads.len(), 2);

    let mut snap = snapshot("PR1", t(11, 0), &[Collection::ReviewComments], &[]);
    snap.present_threads.insert("TH2".into());
    b.threads.clear();
    b.pr_snapshots = vec![snap];
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(ds.threads.keys().collect::<Vec<_>>(), vec!["TH2"]);
}

#[test]
fn force_push_keeps_old_commit_link_and_marks_its_event_removed() {
    let mut s = store_with_base();
    let old = EventId::pr_commit("PR1", "old1");
    let new = EventId::pr_commit("PR1", "new1");
    let link = |sha: &str, current: bool| PrCommitLink {
        pr_id: "PR1".into(),
        repository_id: "R1".into(),
        sha: sha.into(),
        is_current: current,
    };

    let b = WriteBatch {
        account: "alice".into(),
        events: vec![pr_commit_event("PR1", "R1", "old1", t(1, 11))],
        pr_commits: vec![link("old1", true)],
        pr_snapshots: vec![snapshot(
            "PR1",
            t(10, 0),
            &[Collection::Commits],
            std::slice::from_ref(&old),
        )],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert!(!event_by_id(&alice_dataset(&s), &old).is_removed());

    // After a force push only the new commit is current.
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![pr_commit_event("PR1", "R1", "new1", t(4, 11))],
        pr_commits: vec![link("new1", true)],
        pr_snapshots: vec![snapshot(
            "PR1",
            t(11, 0),
            &[Collection::Commits],
            std::slice::from_ref(&new),
        )],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(
        event_by_id(&ds, &old).meta.removed_observed_at,
        Some(t(11, 0))
    );
    assert!(!event_by_id(&ds, &new).is_removed());
    // The history of the old commit is kept.
    assert_eq!(
        ds.events
            .iter()
            .filter(|e| e.event_type == EventType::PrCommit)
            .count(),
        2
    );
    assert_eq!(s.integrity_check().unwrap(), Vec::<String>::new());

    // An explicit non-current link also marks the event removed.
    let b = WriteBatch {
        account: "alice".into(),
        pr_commits: vec![link("new1", false)],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert!(event_by_id(&alice_dataset(&s), &new).is_removed());
}

fn file_store_with_base(dir: &tempfile::TempDir) -> (Store, std::path::PathBuf) {
    let path = dir.path().join("ghusage.db");
    let mut s = Store::open(&path).unwrap();
    s.apply(&base_batch()).unwrap();
    (s, path)
}

/// Result of a `count(*)` query, read straight from the database file.
fn count_rows(path: &std::path::Path, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn march() -> ghusage_core::metrics::Options {
    ghusage_core::metrics::Options {
        period: Period::new(t(1, 0), "2026-04-01T00:00:00Z".parse().unwrap()).unwrap(),
        zone: ghusage_core::time::Zone::utc(),
        filter: ghusage_core::metrics::Filter::default(),
        commit_basis: ghusage_core::metrics::CommitDateBasis::Committer,
    }
}

#[test]
fn same_sha_linked_to_two_pull_requests_is_two_links() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, path) = file_store_with_base(&dir);
    let link = |pr_id: &str, sha: &str, current: bool| PrCommitLink {
        pr_id: pr_id.into(),
        repository_id: "R1".into(),
        sha: sha.into(),
        is_current: current,
    };
    let shared = "ddd444";
    let b = WriteBatch {
        account: "alice".into(),
        pull_requests: vec![pr("PR2", "R1", 2)],
        events: vec![
            pr_commit_event("PR1", "R1", shared, t(4, 11)),
            pr_commit_event("PR2", "R1", shared, t(4, 11)),
        ],
        pr_commits: vec![link("PR1", shared, true), link("PR2", shared, true)],
        pr_snapshots: vec![
            snapshot(
                "PR1",
                t(10, 0),
                &[Collection::Commits],
                &[EventId::pr_commit("PR1", shared)],
            ),
            snapshot(
                "PR2",
                t(10, 0),
                &[Collection::Commits],
                &[EventId::pr_commit("PR2", shared)],
            ),
        ],
        ..Default::default()
    };
    s.apply(&b).unwrap();

    // One commit object in the repository, linked from both pull requests.
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM commits WHERE repository_id = 'R1' AND sha = 'ddd444'"
        ),
        1
    );
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM pull_request_commits WHERE sha = 'ddd444' AND is_current = 1"
        ),
        2
    );
    // Distinct (pull request, sha) pairs: (PR1, ddd444) and (PR2, ddd444) = 2.
    // The globally counted commits stay the base batch's single aaa111.
    let sum = ghusage_core::metrics::summary(&alice_dataset(&s), &march());
    assert_eq!((sum.pr_commits, sum.commits), (2, 1));

    // A force push on PR2 replaces the commit there only; PR1 keeps its link.
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![pr_commit_event("PR2", "R1", "eee555", t(5, 11))],
        pr_commits: vec![link("PR2", "eee555", true)],
        pr_snapshots: vec![snapshot(
            "PR2",
            t(11, 0),
            &[Collection::Commits],
            &[EventId::pr_commit("PR2", "eee555")],
        )],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM pull_request_commits \
             WHERE pr_id = 'PR1' AND sha = 'ddd444' AND is_current = 1"
        ),
        1
    );
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM pull_request_commits \
             WHERE pr_id = 'PR2' AND sha = 'ddd444' AND is_current = 0"
        ),
        1
    );
    let ds = alice_dataset(&s);
    assert!(!event_by_id(&ds, &EventId::pr_commit("PR1", shared)).is_removed());
    assert_eq!(
        event_by_id(&ds, &EventId::pr_commit("PR2", shared))
            .meta
            .removed_observed_at,
        Some(t(11, 0))
    );
    // Now (PR1, ddd444) and (PR2, eee555): still 2 pairs.
    assert_eq!(ghusage_core::metrics::summary(&ds, &march()).pr_commits, 2);
}

#[test]
fn reapplying_the_same_review_thread_keeps_one_thread() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, path) = file_store_with_base(&dir);
    s.apply(&base_batch()).unwrap();
    s.apply(&base_batch()).unwrap();
    // The same thread twice in one batch, the later copy resolved.
    let mut resolved = thread("TH1", "PR1");
    resolved.is_resolved = true;
    let b = WriteBatch {
        account: "alice".into(),
        threads: vec![thread("TH1", "PR1"), resolved.clone()],
        ..Default::default()
    };
    s.apply(&b).unwrap();

    assert_eq!(count_rows(&path, "SELECT count(*) FROM review_threads"), 1);
    let ds = alice_dataset(&s);
    assert_eq!(ds.threads.len(), 1);
    assert_eq!(ds.threads["TH1"], resolved);
    // PR1 is active in March (opened 03-01 09:00), so its one thread counts:
    // total 1, resolved 1, open 0.
    let threads = ghusage_core::metrics::snapshot(&ds, &march()).threads;
    assert_eq!((threads.total, threads.resolved, threads.open), (1, 1, 0));
}

// ---------------------------------------------------------------------------
// Atomicity and validation

#[test]
fn failing_batch_persists_nothing() {
    let mut s = store_with_base();
    let before = s.stats().unwrap();
    let mut b = WriteBatch {
        account: "alice".into(),
        repositories: vec![repo("R3", "x", "new-repo")],
        pull_requests: vec![pr("PR9", "R3", 9)],
        events: vec![commit_event("R3", "ddd444", t(5, 0))],
        coverage: vec![CoverageRecord {
            kind: DataKind::Issues,
            start: t(1, 0),
            end: t(2, 0),
            status: CoverageStatus::Partial,
            scope: "issues".into(),
            description: "issues".into(),
            reason: Some("rate limited".into()),
            recorded_at: t(11, 0),
        }],
        cursors: vec![("commits".into(), "cursor-2".into())],
        ..Default::default()
    };
    // The last event refers to a repository that does not exist anywhere.
    b.events.push(commit_event("R404", "eee555", t(5, 0)));
    let err = s.apply(&b).unwrap_err();
    assert!(matches!(err, StorageError::Data(_)), "{err}");
    assert!(err.to_string().contains("R404"));

    let after = s.stats().unwrap();
    assert_eq!(before, after);
    assert_eq!(
        s.cursor("alice", "commits").unwrap().as_deref(),
        Some("cursor-1")
    );
    assert_eq!(s.coverage("alice").unwrap().len(), 1);
    assert_eq!(s.find_pr("x", "new-repo", 9).unwrap(), None);
}

#[test]
fn events_of_an_unknown_pull_request_are_rejected() {
    let mut s = store_with_base();
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![comment_event("PR404", "C9", t(3, 0))],
        ..Default::default()
    };
    assert!(matches!(s.apply(&b), Err(StorageError::Data(_))));
    assert_eq!(s.stats().unwrap().events, 5);
}

#[test]
fn hostile_looking_text_is_stored_verbatim() {
    let mut s = store_with_base();
    let evil = "'; DROP TABLE activity_events; --";
    let mut p = pr("PR2", "R1", 2);
    p.title = evil.into();
    let mut e = comment_event("PR2", evil, t(3, 0));
    e.actor = Actor::new(None, Some(evil.into()), None);
    e.url = Some(format!("https://example.com/?q={evil}"));
    e.meta.set_target(Some("\" OR 1=1 --".into()));
    let b = WriteBatch {
        account: evil.into(),
        repositories: vec![repo("R9", evil, "x\"y")],
        pull_requests: vec![p],
        events: vec![e.clone()],
        cursors: vec![(evil.into(), evil.into())],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    s.set_meta(evil, evil).unwrap();
    assert_eq!(s.meta(evil).unwrap().as_deref(), Some(evil));
    assert_eq!(s.cursor(evil, evil).unwrap().as_deref(), Some(evil));
    let ds = s.load_dataset(&subject(evil), false, None).unwrap();
    assert_eq!(ds.pull_requests["PR2"].title, evil);
    assert_eq!(event_by_id(&ds, &e.event_id), &e);
    assert_eq!(ds.repositories["R9"].owner, evil);
    assert_eq!(s.find_pr(evil, "x\"y", 2).unwrap(), None);
    assert_eq!(s.stats().unwrap().events, 6);
    assert_eq!(s.integrity_check().unwrap(), Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// Loading

#[test]
fn range_selects_by_event_time_or_commit_author_date() {
    let mut s = store_with_base();
    // Committed on the 20th, authored on the 5th.
    let mut rebased = commit_event("R1", "fff666", t(20, 0));
    rebased.meta.set_author_date(Some(t(5, 0)));
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![rebased.clone(), commit_event("R1", "ggg777", t(25, 0))],
        ..Default::default()
    };
    s.apply(&b).unwrap();

    let first_week = Period::new(t(1, 0), t(8, 0)).unwrap();
    let ds = s
        .load_dataset(&subject("alice"), true, Some(first_week))
        .unwrap();
    let ids: HashSet<_> = ds.events.iter().map(|e| e.event_id.clone()).collect();
    assert_eq!(ids.len(), 6, "{ids:?}");
    assert!(ids.contains(&rebased.event_id));
    assert!(!ids.contains(&EventId::commit("R1", "ggg777")));
    // Entities are loaded regardless of the range.
    assert_eq!(ds.pull_requests.len(), 1);
    assert_eq!(ds.issues.len(), 1);

    // The end of the range is exclusive, also at sub-second precision.
    let edge = Period::new(t(1, 0), t(1, 10)).unwrap();
    let ds = s.load_dataset(&subject("alice"), true, Some(edge)).unwrap();
    assert!(
        !ds.events
            .iter()
            .any(|e| e.event_id == EventId::commit("R1", "aaa111"))
    );
    let just_after = Period::new(t(1, 10), t(1, 10) + SignedDuration::from_nanos(1)).unwrap();
    let ds = s
        .load_dataset(&subject("alice"), true, Some(just_after))
        .unwrap();
    assert_eq!(ds.events.len(), 1);
}

#[test]
fn accounts_do_not_see_each_others_data() {
    let mut s = store_with_base();
    let b = WriteBatch {
        account: "bob".into(),
        repositories: vec![repo("R1", "alice", "tool"), repo("RB", "bob", "own")],
        events: vec![commit_event("RB", "bbb000", t(2, 0))],
        coverage: vec![],
        cursors: vec![("commits".into(), "bob-cursor".into())],
        ..Default::default()
    };
    s.apply(&b).unwrap();

    let bob = s.load_dataset(&subject("bob"), false, None).unwrap();
    assert_eq!(bob.events.len(), 1);
    assert_eq!(bob.repositories.len(), 2);
    assert_eq!(bob.pull_requests, std::collections::BTreeMap::new());
    assert_eq!(bob.coverage, Vec::new());

    let alice = alice_dataset(&s);
    assert_eq!(alice.events.len(), 5);
    assert!(!alice.repositories.contains_key("RB"));
    assert_eq!(
        s.cursor("alice", "commits").unwrap().as_deref(),
        Some("cursor-1")
    );
    assert_eq!(
        s.cursor("bob", "commits").unwrap().as_deref(),
        Some("bob-cursor")
    );

    let nobody = s.load_dataset(&subject("carol"), false, None).unwrap();
    assert_eq!(nobody.events, Vec::new());
    assert_eq!(nobody.repositories, std::collections::BTreeMap::new());
    // Shared repository rows are not duplicated.
    assert_eq!(s.stats().unwrap().repositories, 3);
}

#[test]
fn pull_request_dataset_contains_all_its_activity() {
    let s = store_with_base();
    let ds = s.load_pr_dataset(&subject("alice"), true, "PR1").unwrap();
    assert_eq!(ds.pull_requests.len(), 1);
    assert_eq!(ds.events.len(), 3);
    assert!(
        ds.events
            .iter()
            .all(|e| e.parent_pr_id.as_deref() == Some("PR1"))
    );
    assert_eq!(ds.threads.len(), 1);
    assert_eq!(ds.repositories.keys().collect::<Vec<_>>(), vec!["R1"]);
    assert_eq!(ds.coverage.len(), 1);
    let none = s.load_pr_dataset(&subject("alice"), true, "PR404").unwrap();
    assert_eq!(none.pull_requests, std::collections::BTreeMap::new());
    assert_eq!(none.events, Vec::new());
}

// ---------------------------------------------------------------------------
// Sync bookkeeping, stats, clearing

#[test]
fn sync_runs_are_recorded() {
    let mut s = Store::open_in_memory().unwrap();
    assert_eq!(s.last_sync_run("alice").unwrap(), None);
    let period = Period::new(t(1, 0), t(8, 0)).unwrap();
    let first = s.begin_sync_run("alice", Some(period), t(9, 0)).unwrap();
    s.finish_sync_run(first, "success", t(9, 1), Some("{\"requests\":3}"), None)
        .unwrap();
    let second = s.begin_sync_run("alice", None, t(10, 0)).unwrap();
    let run = s.last_sync_run("Alice").unwrap().unwrap();
    assert_eq!(run.id, second);
    assert_eq!(run.status, "running");
    assert_eq!(run.finished_at, None);
    s.finish_sync_run(second, "failed", t(10, 2), None, Some("network down"))
        .unwrap();
    let run = s.last_sync_run("alice").unwrap().unwrap();
    assert_eq!(run.status, "failed");
    assert_eq!(run.message.as_deref(), Some("network down"));
    assert_eq!(run.finished_at, Some(t(10, 2)));
    assert!(matches!(
        s.finish_sync_run(999, "success", t(10, 3), None, None),
        Err(StorageError::Data(_))
    ));
    assert_eq!(s.last_sync_run("bob").unwrap(), None);
}

#[test]
fn stats_report_counts_and_file_size() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    let mut s = Store::open(&path).unwrap();
    s.apply(&base_batch()).unwrap();
    let st = s.stats().unwrap();
    assert_eq!(st.path.as_deref(), Some(path.as_path()));
    assert!(st.file_size_bytes > 0);
    assert_eq!(st.schema_version, Store::supported_schema_version());
    assert_eq!(s.schema_version().unwrap(), st.schema_version);
    assert_eq!(
        (
            st.repositories,
            st.pull_requests,
            st.issues,
            st.events,
            st.accounts
        ),
        (2, 1, 1, 5, 1)
    );
}

#[test]
fn clearing_removes_data_but_keeps_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    let mut s = Store::open(&path).unwrap();
    s.apply(&base_batch()).unwrap();
    s.set_meta("k", "v").unwrap();
    s.begin_sync_run("alice", None, t(9, 0)).unwrap();
    s.clear().unwrap();
    let st = s.stats().unwrap();
    assert_eq!(
        (
            st.repositories,
            st.pull_requests,
            st.issues,
            st.events,
            st.accounts
        ),
        (0, 0, 0, 0, 0)
    );
    assert_eq!(st.schema_version, Store::supported_schema_version());
    assert_eq!(s.meta("k").unwrap(), None);
    assert_eq!(s.last_sync_run("alice").unwrap(), None);
    assert_eq!(s.integrity_check().unwrap(), Vec::<String>::new());
    // Still usable afterwards.
    s.apply(&base_batch()).unwrap();
    assert_eq!(s.stats().unwrap().events, 5);
    drop(s);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.stats().unwrap().events, 5);
}

// ---------------------------------------------------------------------------
// Files on disk: persistence, corruption, versions, permissions, locking

#[test]
fn data_survives_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested").join("ghusage.db");
    {
        let mut s = Store::open(&path).unwrap();
        s.apply(&base_batch()).unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(alice_dataset(&s).events.len(), 5);
    assert_eq!(s.integrity_check().unwrap(), Vec::<String>::new());
}

#[test]
fn file_that_is_not_a_database_is_reported_as_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    std::fs::write(
        &path,
        b"this is definitely not sqlite, just some garbage bytes \x00\xff",
    )
    .unwrap();
    let err = Store::open(&path).expect_err("garbage must not open");
    assert!(matches!(err, StorageError::Corrupt(_)), "{err:?}");
    assert!(err.to_string().contains("not a SQLite database"), "{err}");
    // The file is left alone.
    assert!(
        std::fs::read(&path)
            .unwrap()
            .starts_with(b"this is definitely")
    );
}

#[test]
fn truncated_database_is_reported_as_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    {
        let mut s = Store::open(&path).unwrap();
        let mut b = base_batch();
        // Enough rows to span many pages.
        for i in 0..2000 {
            b.events
                .push(commit_event("R1", &format!("{i:040x}"), t(3, 0)));
        }
        s.apply(&b).unwrap();
    }
    let len = std::fs::metadata(&path).unwrap().len();
    assert!(len > 8192);
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(len / 3).unwrap();
    drop(file);

    let result = Store::open(&path).and_then(|s| {
        s.load_dataset(&subject("alice"), true, None)?;
        let problems = s.integrity_check()?;
        if problems.is_empty() {
            Ok(())
        } else {
            Err(StorageError::Corrupt(problems.join("; ")))
        }
    });
    let err = result.expect_err("a truncated database must be detected");
    assert!(matches!(err, StorageError::Corrupt(_)), "{err:?}");
}

#[test]
fn database_from_a_newer_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE future (x); PRAGMA user_version = 4242;")
            .unwrap();
    }
    let err = Store::open(&path).expect_err("newer schema must be refused");
    match err {
        StorageError::TooNew { found, supported } => {
            assert_eq!(found, 4242);
            assert_eq!(supported, Store::supported_schema_version());
        }
        other => panic!("unexpected error {other:?}"),
    }
    // Nothing was changed.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let v: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 4242);
}

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn running_as_root() -> bool {
    // Permission checks do not apply to the superuser.
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

#[cfg(unix)]
#[test]
fn read_only_cache_returns_an_error_and_keeps_data() {
    if running_as_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    {
        let mut s = Store::open(&path).unwrap();
        s.apply(&base_batch()).unwrap();
    }
    set_mode(&path, 0o444);
    set_mode(dir.path(), 0o555);

    let mut extra = WriteBatch {
        account: "alice".into(),
        ..Default::default()
    };
    extra.events.push(commit_event("R1", "zzz999", t(6, 0)));
    match Store::open(&path) {
        Ok(mut s) => assert!(s.apply(&extra).is_err()),
        Err(e) => assert_ne!(e.to_string(), ""),
    }

    set_mode(dir.path(), 0o755);
    set_mode(&path, 0o644);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.stats().unwrap().events, 5);
    assert_eq!(s.integrity_check().unwrap(), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn read_only_cache_can_be_opened_for_reading() {
    if running_as_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    {
        let mut s = Store::open(&path).unwrap();
        s.apply(&base_batch()).unwrap();
    }
    set_mode(&path, 0o444);
    set_mode(dir.path(), 0o555);

    let opened = Store::open(&path).err().map(|e| e.is_read_only());
    let reader = Store::open_read_only(&path).map(|s| s.stats().map(|st| st.events));
    let mut extra = WriteBatch {
        account: "alice".into(),
        ..Default::default()
    };
    extra.events.push(commit_event("R1", "zzz999", t(6, 0)));
    let write = Store::open_read_only(&path).map(|mut s| s.apply(&extra).is_err());

    set_mode(dir.path(), 0o755);
    set_mode(&path, 0o644);
    assert_eq!(opened, Some(true));
    assert_eq!(reader.unwrap().unwrap(), 5);
    assert!(write.unwrap(), "writes through a read-only store must fail");
    assert_eq!(Store::open(&path).unwrap().stats().unwrap().events, 5);
}

#[test]
fn opening_a_missing_cache_read_only_fails_without_creating_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    assert!(Store::open_read_only(&path).is_err());
    assert!(!path.exists());
}

#[test]
fn second_sync_lock_is_refused_until_the_first_is_released() {
    let dir = tempfile::tempdir().unwrap();
    let first = SyncLock::acquire(dir.path()).unwrap();
    assert_eq!(first.path(), dir.path().join("sync.lock"));
    match SyncLock::acquire(dir.path()) {
        Err(StorageError::Locked(p)) => assert_eq!(p, dir.path().join("sync.lock")),
        Err(other) => panic!("unexpected error {other:?}"),
        Ok(_) => panic!("second lock must be refused"),
    }
    drop(first);
    let again = SyncLock::acquire(dir.path()).unwrap();
    drop(again);
}

#[test]
fn lock_is_refused_across_threads() {
    let dir = tempfile::tempdir().unwrap();
    let _held = SyncLock::acquire(dir.path()).unwrap();
    let d = dir.path().to_path_buf();
    let other = std::thread::spawn(move || SyncLock::acquire(&d).map(|_| ()))
        .join()
        .unwrap();
    assert!(matches!(other, Err(StorageError::Locked(_))));
}

#[test]
fn two_connections_can_read_while_one_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ghusage.db");
    let mut writer = Store::open(&path).unwrap();
    writer.apply(&base_batch()).unwrap();
    let reader = Store::open(&path).unwrap();
    let mut b = WriteBatch {
        account: "alice".into(),
        ..Default::default()
    };
    b.events.push(commit_event("R1", "hhh888", t(6, 0)));
    writer.apply(&b).unwrap();
    assert_eq!(alice_dataset(&reader).events.len(), 6);
}

#[test]
fn actor_kinds_and_unknown_actors_round_trip() {
    let mut s = store_with_base();
    let mut e = comment_event("PR1", "C2", t(3, 0));
    e.actor = Actor::unknown();
    let mut e2 = comment_event("PR1", "C3", t(3, 1));
    e2.actor = Actor::new(Some("B1".into()), Some("ci[bot]".into()), None);
    let b = WriteBatch {
        account: "alice".into(),
        events: vec![e.clone(), e2.clone()],
        ..Default::default()
    };
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(event_by_id(&ds, &e.event_id).actor, Actor::unknown());
    assert_eq!(event_by_id(&ds, &e2.event_id).actor.kind, ActorKind::Bot);
}

#[test]
fn a_period_brings_every_event_of_its_active_pull_requests() {
    // Lifetime timings (e.g. time to first review) need a pull request's
    // events from before the period too.
    let mut s = Store::open_in_memory().unwrap();
    s.apply(&base_batch()).unwrap();
    let period = Period::new(t(2, 0), t(3, 0)).unwrap();
    let ds = s
        .load_dataset(&subject("alice"), true, Some(period))
        .unwrap();
    let mut ids: Vec<String> = ds.events.iter().map(|e| e.event_id.0.clone()).collect();
    ids.sort();
    // In the period: review RV1 and comment C1 of PR1. Also PR1's opening
    // on day 1. Not the commit or the issue of day 1, which belong to no
    // active pull request.
    let mut expected = vec![
        EventId::review("RV1").0,
        EventId::comment("C1").0,
        EventId::pr_created("PR1").0,
    ];
    expected.sort();
    assert_eq!(ids, expected);
    // Counting still uses the period only: PR1 was not created in it.
    let opts = ghusage_core::metrics::Options {
        period,
        zone: ghusage_core::time::Zone::utc(),
        filter: ghusage_core::metrics::Filter::default(),
        commit_basis: ghusage_core::metrics::CommitDateBasis::default(),
    };
    assert_eq!(ghusage_core::metrics::summary(&ds, &opts).prs_created, 0);
}

#[test]
fn a_period_brings_earlier_events_only_of_the_subjects_own_pull_requests() {
    // Lifetime timings cover only the subject's pull requests, so history
    // before the period is not loaded for other people's pull requests.
    let mut s = Store::open_in_memory().unwrap();
    s.apply(&base_batch()).unwrap();
    let mut bobs = pr("PR2", "R2", 2);
    bobs.author = user("bob");
    s.apply(&WriteBatch {
        account: "alice".into(),
        pull_requests: vec![bobs],
        events: vec![
            comment_event("PR2", "C20", t(1, 11)),
            comment_event("PR2", "C21", t(2, 14)),
        ],
        ..Default::default()
    })
    .unwrap();
    let period = Period::new(t(2, 0), t(3, 0)).unwrap();
    let ds = s
        .load_dataset(&subject("alice"), true, Some(period))
        .unwrap();
    let ids: HashSet<String> = ds.events.iter().map(|e| e.event_id.0.clone()).collect();
    assert!(ids.contains(&EventId::comment("C21").0));
    assert!(!ids.contains(&EventId::comment("C20").0));
    assert!(ids.contains(&EventId::pr_created("PR1").0));
}

#[test]
fn ranged_load_preserves_pr_events_across_account_scoped_batch_boundaries() {
    let period = Period::new(t(2, 0), t(3, 0)).unwrap();
    for pr_count in [499_usize, 500, 501, 1001] {
        let mut store = Store::open_in_memory().unwrap();
        store
            .apply(&WriteBatch {
                account: "alice".into(),
                repositories: vec![repo("R1", "alice", "tool")],
                ..Default::default()
            })
            .unwrap();

        let mut pull_requests = Vec::with_capacity(pr_count);
        let mut alice_events = Vec::with_capacity(pr_count * 2);
        let mut bob_events = Vec::with_capacity(pr_count);
        for index in 0..pr_count {
            let pr_id = format!("PR_BATCH_{index}");
            pull_requests.push(pr(&pr_id, "R1", index as u64 + 1));
            alice_events.push(event(
                EventId::pr_created(&pr_id),
                EventType::PrOpened,
                "R1",
                Some(&pr_id),
                t(1, 8),
            ));
            alice_events.push(comment_event(
                &pr_id,
                &format!("ALICE_BATCH_{index}"),
                t(2, 12),
            ));
            let mut bob_event = comment_event(&pr_id, &format!("BOB_BATCH_{index}"), t(2, 13));
            bob_event.actor = user("bob");
            bob_events.push(bob_event);
        }
        store
            .apply(&WriteBatch {
                account: "alice".into(),
                pull_requests,
                events: alice_events,
                ..Default::default()
            })
            .unwrap();
        store
            .apply(&WriteBatch {
                account: "bob".into(),
                events: bob_events,
                ..Default::default()
            })
            .unwrap();

        let subject = subject("alice");
        let all_events = store.load_dataset(&subject, true, None).unwrap();
        let active_own_prs: HashSet<String> = all_events
            .events
            .iter()
            .filter(|e| period.contains(e.occurred_at))
            .filter_map(|e| e.parent_pr_id.as_deref())
            .filter(|id| {
                all_events
                    .pull_requests
                    .get(*id)
                    .is_some_and(|pr| pr.author.is(&subject))
            })
            .map(str::to_owned)
            .collect();
        let mut expected = all_events;
        expected.events.retain(|e| {
            period.contains(e.occurred_at)
                || e.parent_pr_id
                    .as_deref()
                    .is_some_and(|id| active_own_prs.contains(id))
        });

        let actual = store.load_dataset(&subject, true, Some(period)).unwrap();
        let actual_ids: HashSet<_> = actual.events.iter().map(|e| e.event_id.as_str()).collect();
        assert_eq!(actual.events.len(), pr_count * 2, "{pr_count} PRs");
        assert_eq!(actual_ids.len(), actual.events.len(), "{pr_count} PRs");
        assert!(
            actual
                .events
                .iter()
                .all(|e| !e.event_id.as_str().contains("BOB_BATCH_")),
            "another account's events leaked for {pr_count} PRs"
        );
        assert!(
            actual.events.iter().any(|e| {
                e.event_type == EventType::PrOpened && !period.contains(e.occurred_at)
            }),
            "related events outside the period were lost for {pr_count} PRs"
        );

        assert_eq!(actual.events, expected.events, "{pr_count} PRs");
        assert_eq!(actual.repositories, expected.repositories, "{pr_count} PRs");
        assert_eq!(
            actual.pull_requests, expected.pull_requests,
            "{pr_count} PRs"
        );
        assert_eq!(actual.issues, expected.issues, "{pr_count} PRs");
        assert_eq!(actual.threads, expected.threads, "{pr_count} PRs");
        assert_eq!(actual.coverage, expected.coverage, "{pr_count} PRs");
        assert_eq!(actual.commit_stats, expected.commit_stats, "{pr_count} PRs");
        assert_eq!(actual.pr_diffs, expected.pr_diffs, "{pr_count} PRs");
        assert_eq!(
            actual.lines_excluded, expected.lines_excluded,
            "{pr_count} PRs"
        );

        let options = ghusage_core::metrics::Options {
            period,
            zone: ghusage_core::time::Zone::utc(),
            filter: ghusage_core::metrics::Filter::default(),
            commit_basis: ghusage_core::metrics::CommitDateBasis::default(),
        };
        assert_eq!(
            ghusage_core::metrics::summary(&actual, &options),
            ghusage_core::metrics::summary(&expected, &options),
            "summary for {pr_count} PRs"
        );
        assert_eq!(
            ghusage_core::metrics::breakdown(
                &actual,
                &options,
                ghusage_core::time::Granularity::Day,
            ),
            ghusage_core::metrics::breakdown(
                &expected,
                &options,
                ghusage_core::time::Granularity::Day,
            ),
            "daily breakdown for {pr_count} PRs"
        );
        assert_eq!(
            ghusage_core::metrics::by_repository(&actual, &options),
            ghusage_core::metrics::by_repository(&expected, &options),
            "repository summary for {pr_count} PRs"
        );
        assert_eq!(
            ghusage_core::metrics::snapshot(&actual, &options),
            ghusage_core::metrics::snapshot(&expected, &options),
            "snapshot for {pr_count} PRs"
        );
    }
}

#[cfg(unix)]
#[test]
fn cache_files_are_private_to_the_user() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("data");
    let path = dir.join("ghusage.db");
    let mut s = Store::open(&path).unwrap();
    s.apply(&base_batch()).unwrap();
    // The cache holds private repository names and titles.
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&path), 0o600);
    let wal = dir.join("ghusage.db-wal");
    if wal.exists() {
        assert_eq!(mode(&wal), 0o600);
    }
    let lock = SyncLock::acquire(&dir).unwrap();
    assert_eq!(mode(lock.path()), 0o600);
}

#[cfg(unix)]
#[test]
fn restricting_a_data_directory_does_not_follow_a_symbolic_link() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("target");
    std::fs::create_dir(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    ghusage_storage::create_or_restrict_private_dir(&link).unwrap();
    assert_eq!(mode(&target), 0o755);

    // A real directory is still tightened.
    let dir = root.path().join("dir");
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    ghusage_storage::create_or_restrict_private_dir(&dir).unwrap();
    assert_eq!(mode(&dir), 0o700);
}

#[test]
fn commit_statistics_are_stored_and_unknown_ones_stay_absent() {
    use ghusage_core::metrics::LineCounts;
    use ghusage_storage::CommitStats;
    let mut s = store_with_base();
    let mut b = WriteBatch {
        account: "alice".into(),
        events: vec![commit_event("R1", "bbb222", t(1, 11))],
        ..Default::default()
    };
    b.commit_stats.push(CommitStats {
        repository_id: "R1".into(),
        // Upper case: matched like every other SHA.
        sha: "AAA111".into(),
        counts: LineCounts {
            additions: 12,
            deletions: 3,
        },
        observed_at: t(2, 0),
    });
    s.apply(&b).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(
        ds.commit_stats
            .get(EventId::commit("R1", "aaa111").as_str()),
        Some(&LineCounts {
            additions: 12,
            deletions: 3
        })
    );
    // Never fetched: no entry, rather than zero.
    assert!(
        !ds.commit_stats
            .contains_key(EventId::commit("R1", "bbb222").as_str())
    );
    // Applying the same statistics again changes nothing.
    s.apply(&b).unwrap();
    assert_eq!(alice_dataset(&s).commit_stats.len(), 1);
}

#[test]
fn pull_request_diff_keeps_the_latest_observation() {
    use ghusage_core::metrics::PrDiff;
    let mut s = store_with_base();
    let diff = |additions: u64, at: Timestamp| PrDiff {
        additions,
        deletions: 1,
        changed_files: 2,
        observed_at: at,
    };
    let batch = |d: PrDiff| WriteBatch {
        account: "alice".into(),
        pr_diffs: vec![("PR1".into(), d)],
        ..Default::default()
    };
    s.apply(&batch(diff(40, t(3, 0)))).unwrap();
    // An older observation arriving later does not replace it.
    s.apply(&batch(diff(10, t(2, 0)))).unwrap();
    let ds = alice_dataset(&s);
    assert_eq!(ds.pr_diffs["PR1"], diff(40, t(3, 0)));
    // The pull request's own dataset carries it too.
    let one = s.load_pr_dataset(&subject("alice"), true, "PR1").unwrap();
    assert_eq!(one.pr_diffs["PR1"].additions, 40);
    s.apply(&batch(diff(55, t(4, 0)))).unwrap();
    assert_eq!(alice_dataset(&s).pr_diffs["PR1"].additions, 55);
}

/// A sync of one pull request of R1 whose head commit `sha` has the check
/// run `node` and the commit status `status`.
fn shared_head_batch(pr_id: &str, number: u64, sha: &str, viewed: bool) -> WriteBatch {
    let mut p = pr(pr_id, "R1", number);
    p.head_sha = Some(sha.into());
    let mut run = check_run_event("CR_SHARED", sha, CheckOutcome::Failure, t(2, 10));
    run.parent_pr_id = Some(pr_id.into());
    let mut status = check_run_event("ST_SHARED", sha, CheckOutcome::Success, t(2, 11));
    status.event_id = EventId::commit_status("ST_SHARED");
    status.event_type = EventType::CommitStatus;
    status.parent_pr_id = Some(pr_id.into());
    WriteBatch {
        account: "alice".into(),
        repositories: vec![repo("R1", "alice", "tool")],
        pull_requests: vec![p],
        events: vec![run, status],
        viewed_pull_requests: if viewed { vec![pr_id.into()] } else { vec![] },
        ..Default::default()
    }
}

/// The pull request each shared check is stored under, in the events and in
/// the checks table.
fn shared_check_owners(path: &std::path::Path) -> Vec<(String, Option<String>, Option<String>)> {
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT e.event_id, e.parent_pr_id, c.pr_id FROM activity_events e \
             LEFT JOIN check_runs c ON c.event_id = e.event_id \
             WHERE e.event_id IN ('check:CR_SHARED', 'status:ST_SHARED') ORDER BY e.event_id",
        )
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn checks_of_a_head_shared_by_two_pull_requests_belong_to_one_regardless_of_order() {
    let owners = |first: &WriteBatch, second: &WriteBatch, ids: [&str; 2]| {
        let dir = tempfile::tempdir().unwrap();
        let (mut s, path) = file_store_with_base(&dir);
        s.apply(first).unwrap();
        s.apply(second).unwrap();
        let once = shared_check_owners(&path);
        // Fetching both again, in either order, changes nothing.
        s.apply(second).unwrap();
        s.apply(first).unwrap();
        assert_eq!(shared_check_owners(&path), once);
        let per_pr = |pr_id: &str| {
            s.load_pr_dataset(&subject("alice"), true, pr_id)
                .unwrap()
                .events
                .iter()
                .filter(|e| {
                    matches!(e.event_type, EventType::CheckRun | EventType::CommitStatus)
                        && e.parent_pr_id.as_deref() == Some(pr_id)
                })
                .count()
        };
        (once, per_pr(ids[0]), per_pr(ids[1]))
    };
    // The pull request with the lower number keeps the checks, whichever
    // was fetched last, also when its id sorts after the other one; the
    // checks are counted once in total.
    for (low, high) in [("PR1", "PR2"), ("PRz", "PRa")] {
        let one = shared_head_batch(low, 1, "fff666", false);
        let two = shared_head_batch(high, 2, "fff666", false);
        let expected = (shared_checks_owned_by(low), 2, 0);
        assert_eq!(owners(&one, &two, [low, high]), expected);
        assert_eq!(owners(&two, &one, [low, high]), expected);
    }
}

/// Both shared checks stored under `pr_id`.
fn shared_checks_owned_by(pr_id: &str) -> Vec<(String, Option<String>, Option<String>)> {
    ["check:CR_SHARED", "status:ST_SHARED"]
        .into_iter()
        .map(|id| {
            (
                id.to_string(),
                Some(pr_id.to_string()),
                Some(pr_id.to_string()),
            )
        })
        .collect()
}

#[test]
fn viewing_a_pull_request_does_not_take_shared_checks_from_a_synced_one() {
    // PR0 is only viewed; its lower number does not matter.
    let viewed = shared_head_batch("PR0", 0, "fff666", true);
    let synced = shared_head_batch("PR2", 2, "fff666", false);
    for order in [[&viewed, &synced], [&synced, &viewed]] {
        let dir = tempfile::tempdir().unwrap();
        let (mut s, path) = file_store_with_base(&dir);
        s.apply(order[0]).unwrap();
        s.apply(order[1]).unwrap();
        assert_eq!(shared_check_owners(&path), shared_checks_owned_by("PR2"));
        let ci = ci_counts(&s);
        assert_eq!((ci.failed, ci.passed), (1, 1));
    }
}

#[test]
fn checks_shared_by_two_viewed_pull_requests_belong_to_one_regardless_of_order() {
    // Neither pull request is synced by an account: the lower number keeps
    // the checks, also when its id sorts after the other one.
    let low = shared_head_batch("PRz", 1, "fff666", true);
    let high = shared_head_batch("PRa", 2, "fff666", true);
    for order in [[&low, &high], [&high, &low]] {
        let dir = tempfile::tempdir().unwrap();
        let (mut s, path) = file_store_with_base(&dir);
        s.apply(order[0]).unwrap();
        s.apply(order[1]).unwrap();
        assert_eq!(shared_check_owners(&path), shared_checks_owned_by("PRz"));
        s.apply(order[1]).unwrap();
        s.apply(order[0]).unwrap();
        assert_eq!(shared_check_owners(&path), shared_checks_owned_by("PRz"));
        let shown = s
            .load_pr_dataset(&subject("alice"), true, "PRz")
            .unwrap()
            .events
            .iter()
            .filter(|e| e.parent_pr_id.as_deref() == Some("PRz"))
            .filter(|e| matches!(e.event_type, EventType::CheckRun | EventType::CommitStatus))
            .count();
        assert_eq!(shown, 2);
    }
}

#[test]
fn viewed_copy_of_a_pull_request_synced_by_another_account_follows_the_rule() {
    // bob syncs PRz (#1) before its head has any checks; alice syncs PRm
    // (#2) and only views PRz. PRz is synced by an account and has the
    // lower number, so it keeps the checks in either order.
    let mut bob = shared_head_batch("PRz", 1, "fff666", false);
    bob.account = "bob".into();
    bob.events.clear();
    let synced = shared_head_batch("PRm", 2, "fff666", false);
    let viewed = shared_head_batch("PRz", 1, "fff666", true);
    for order in [[&synced, &viewed], [&viewed, &synced]] {
        let dir = tempfile::tempdir().unwrap();
        let (mut s, path) = file_store_with_base(&dir);
        s.apply(&bob).unwrap();
        s.apply(order[0]).unwrap();
        s.apply(order[1]).unwrap();
        assert_eq!(shared_check_owners(&path), shared_checks_owned_by("PRz"));
    }
}

/// A resync of `pr_id` whose head is still `fff666`: its checks were fetched
/// completely (when `complete`) and only `present` was seen.
fn shared_head_resync(
    pr_id: &str,
    number: u64,
    at: Timestamp,
    complete: bool,
    present: &[EventId],
) -> WriteBatch {
    let mut b = shared_head_batch(pr_id, number, "fff666", false);
    b.events.retain(|e| present.contains(&e.event_id));
    let colls: &[Collection] = if complete {
        &[Collection::Checks]
    } else {
        &[Collection::Comments]
    };
    b.pr_snapshots = vec![snapshot(pr_id, at, colls, present)];
    b
}

#[test]
fn removed_check_of_a_shared_head_is_noticed_through_the_other_pull_request() {
    let mut s = store_with_base();
    let run = EventId::check_run("CR_SHARED");
    let status = EventId::commit_status("ST_SHARED");
    s.apply(&shared_head_batch("PR1", 1, "fff666", false))
        .unwrap();
    s.apply(&shared_head_batch("PR2", 2, "fff666", false))
        .unwrap();
    let ci = ci_counts(&s);
    assert_eq!((ci.failed, ci.passed), (1, 1));

    // PR1 keeps the checks but is not fetched again. PR2, with the same
    // head, is: its complete checks no longer have the check run.
    s.apply(&shared_head_resync(
        "PR2",
        2,
        t(11, 0),
        true,
        std::slice::from_ref(&status),
    ))
    .unwrap();
    let ds = alice_dataset(&s);
    let gone = event_by_id(&ds, &run);
    assert_eq!(gone.parent_pr_id.as_deref(), Some("PR1"));
    assert_eq!(gone.meta.removed_observed_at, Some(t(11, 0)));
    assert!(!event_by_id(&ds, &status).is_removed());
    let ci = ci_counts(&s);
    assert_eq!((ci.failed, ci.passed), (0, 1));

    // The same observation again keeps the first removal time and counts.
    s.apply(&shared_head_resync(
        "PR2",
        2,
        t(12, 0),
        true,
        std::slice::from_ref(&status),
    ))
    .unwrap();
    assert_eq!(
        event_by_id(&alice_dataset(&s), &run)
            .meta
            .removed_observed_at,
        Some(t(11, 0))
    );
    let ci = ci_counts(&s);
    assert_eq!((ci.failed, ci.passed), (0, 1));

    // Seen again through PR2: no longer removed.
    s.apply(&shared_head_resync(
        "PR2",
        2,
        t(13, 0),
        true,
        &[run.clone(), status],
    ))
    .unwrap();
    assert!(!event_by_id(&alice_dataset(&s), &run).is_removed());
    let ci = ci_counts(&s);
    assert_eq!((ci.failed, ci.passed), (1, 1));
}

#[test]
fn resync_without_the_shared_head_or_complete_checks_keeps_shared_checks() {
    let mut s = store_with_base();
    s.apply(&shared_head_batch("PR1", 1, "fff666", false))
        .unwrap();
    s.apply(&shared_head_batch("PR2", 2, "fff666", false))
        .unwrap();

    // Checks of PR2 fetched only partly: nothing is concluded.
    s.apply(&shared_head_resync("PR2", 2, t(11, 0), false, &[]))
        .unwrap();
    // PR2 moved to another head: its complete checks say nothing about
    // the checks of PR1's head.
    let mut moved = pr("PR2", "R1", 2);
    moved.head_sha = Some("ggg777".into());
    s.apply(&WriteBatch {
        account: "alice".into(),
        pull_requests: vec![moved],
        pr_snapshots: vec![snapshot("PR2", t(12, 0), &[Collection::Checks], &[])],
        ..Default::default()
    })
    .unwrap();
    // A pull request of another repository with a commit of the same SHA.
    let mut other = pr("PR3", "R2", 3);
    other.head_sha = Some("FFF666".into());
    s.apply(&WriteBatch {
        account: "alice".into(),
        pull_requests: vec![other],
        pr_snapshots: vec![snapshot("PR3", t(13, 0), &[Collection::Checks], &[])],
        ..Default::default()
    })
    .unwrap();

    let ds = alice_dataset(&s);
    assert!(!event_by_id(&ds, &EventId::check_run("CR_SHARED")).is_removed());
    assert!(!event_by_id(&ds, &EventId::commit_status("ST_SHARED")).is_removed());
    let ci = ci_counts(&s);
    assert_eq!((ci.failed, ci.passed), (1, 1));
}

#[test]
fn removed_shared_check_is_noticed_after_its_owner_moved_to_another_head() {
    let mut s = store_with_base();
    let run = EventId::check_run("CR_SHARED");
    let status = EventId::commit_status("ST_SHARED");
    let mut first = shared_head_batch("PR1", 1, "fff666", false);
    first.pr_commits = vec![PrCommitLink {
        pr_id: "PR1".into(),
        repository_id: "R1".into(),
        sha: "fff666".into(),
        is_current: true,
    }];
    s.apply(&first).unwrap();
    s.apply(&shared_head_batch("PR2", 2, "fff666", false))
        .unwrap();
    // PR1 has a new head now; the checks of its old head stay its own.
    let mut moved = pr("PR1", "R1", 1);
    moved.head_sha = Some("hhh888".into());
    s.apply(&WriteBatch {
        account: "alice".into(),
        pull_requests: vec![moved],
        pr_snapshots: vec![snapshot("PR1", t(10, 0), &[Collection::Checks], &[])],
        ..Default::default()
    })
    .unwrap();
    let ci = ci_counts(&s);
    assert_eq!((ci.failed, ci.passed), (1, 1));

    // PR2 still has that commit as its head and no longer sees the run.
    s.apply(&shared_head_resync(
        "PR2",
        2,
        t(11, 0),
        true,
        std::slice::from_ref(&status),
    ))
    .unwrap();
    let ds = alice_dataset(&s);
    let gone = event_by_id(&ds, &run);
    assert_eq!(gone.parent_pr_id.as_deref(), Some("PR1"));
    assert_eq!(gone.meta.removed_observed_at, Some(t(11, 0)));
    assert!(!event_by_id(&ds, &status).is_removed());
}

#[test]
fn account_repositories_match_the_dataset_for_any_range() {
    let mut store = store_with_base();
    let mut private = repo("R3", "acme", "secret");
    private.visibility = Visibility::Private;
    store
        .apply(&WriteBatch {
            account: "alice".into(),
            repositories: vec![private],
            events: vec![commit_event("R3", "ccc333", t(20, 10))],
            ..Default::default()
        })
        .unwrap();
    // Another account's repository is not alice's.
    store
        .apply(&WriteBatch {
            account: "bob".into(),
            repositories: vec![repo("R4", "bob", "other")],
            events: vec![commit_event("R4", "ddd444", t(1, 10))],
            ..Default::default()
        })
        .unwrap();

    let ids = |repos: Vec<Repository>| {
        let mut ids: Vec<String> = repos.into_iter().map(|r| r.id).collect();
        ids.sort();
        ids
    };
    let listed = ids(store.account_repositories("alice").unwrap());
    assert_eq!(listed, ["R1", "R2", "R3"]);
    for range in [
        None,
        Some(Period::new(t(1, 0), t(3, 0)).unwrap()),
        Some(Period::new(t(20, 0), t(21, 0)).unwrap()),
        Some(Period::new(t(25, 0), t(26, 0)).unwrap()),
    ] {
        let ds = store.load_dataset(&subject("alice"), true, range).unwrap();
        assert_eq!(ids(ds.repositories.into_values().collect()), listed);
    }
    assert_eq!(store.account_repositories("carol").unwrap(), []);
}
