//! Lets one or two searches at a time be in flight, and decides which of
//! the waiting searches goes next.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

/// Which searches go first while several wait: pull request searches, then
/// issue searches, then commit searches. Pull requests take the longest to
/// fetch, and fetching them waits for their search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SearchRank {
    PullRequests,
    Issues,
    Commits,
}

/// The place of the requests of one search among those of the others: by
/// rank, then in the order the searches started, so that the next page of
/// a running search goes before a new search of the same rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SearchTurn {
    rank: SearchRank,
    search: u64,
}

struct State {
    in_flight: usize,
    /// How many searches may be in flight at once.
    width: usize,
    /// The requests waiting, each with a ticket in the order they came.
    waiting: BTreeSet<(SearchTurn, u64)>,
}

pub(crate) struct SearchQueue {
    searches: AtomicU64,
    tickets: AtomicU64,
    state: Mutex<State>,
    changed: Notify,
}

impl SearchQueue {
    /// A queue that lets `width` searches be in flight until it is
    /// [narrowed](Self::narrow).
    pub(crate) fn new(width: usize) -> Self {
        Self {
            searches: AtomicU64::new(0),
            tickets: AtomicU64::new(0),
            state: Mutex::new(State {
                in_flight: 0,
                width: width.max(1),
                waiting: BTreeSet::new(),
            }),
            changed: Notify::new(),
        }
    }

    /// Lets only one search be in flight from now on. The searches already
    /// in flight finish first.
    pub(crate) fn narrow(&self) {
        let was = std::mem::replace(&mut self.state().width, 1);
        if was > 1 {
            tracing::debug!("sending searches one at a time from now on");
        }
    }

    /// The turn of a search that starts now.
    pub(crate) fn turn(&self, rank: SearchRank) -> SearchTurn {
        SearchTurn {
            rank,
            search: self.searches.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Waits until fewer searches than the width are in flight and no
    /// request waiting goes before this one.
    pub(crate) async fn acquire(&self, turn: SearchTurn) -> SearchPermit<'_> {
        let key = (turn, self.tickets.fetch_add(1, Ordering::Relaxed));
        self.state().waiting.insert(key);
        let _waiting = Waiting { queue: self, key };
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.take(key) {
                return SearchPermit { queue: self };
            }
            changed.await;
        }
    }

    /// Takes the turn for the request waiting with `key` if it is its turn.
    fn take(&self, key: (SearchTurn, u64)) -> bool {
        let mut state = self.state();
        let first = state.in_flight < state.width && state.waiting.first() == Some(&key);
        if first {
            state.waiting.remove(&key);
            state.in_flight += 1;
        }
        first
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Removes a request that stops waiting before its turn.
struct Waiting<'a> {
    queue: &'a SearchQueue,
    key: (SearchTurn, u64),
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.queue.state().waiting.remove(&self.key) {
            self.queue.changed.notify_waiters();
        }
    }
}

/// The turn of a search in flight, given to the next one when dropped.
pub(crate) struct SearchPermit<'a> {
    queue: &'a SearchQueue,
}

impl Drop for SearchPermit<'_> {
    fn drop(&mut self) {
        self.queue.state().in_flight -= 1;
        self.queue.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    /// Starts a request of `turn` that records `name` once it has its turn
    /// and holds it briefly.
    fn request(
        queue: &Arc<SearchQueue>,
        turn: SearchTurn,
        name: &'static str,
        order: &Arc<Mutex<Vec<&'static str>>>,
    ) -> tokio::task::JoinHandle<()> {
        let (queue, order) = (queue.clone(), order.clone());
        tokio::spawn(async move {
            let _permit = queue.acquire(turn).await;
            order.lock().unwrap().push(name);
            tokio::time::sleep(Duration::from_millis(10)).await;
        })
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    async fn wait_for_waiters(queue: &SearchQueue, count: usize) {
        while queue.state().waiting.len() < count {
            tokio::task::yield_now().await;
        }
    }

    async fn wait_for_in_flight(queue: &SearchQueue, count: usize) {
        while queue.state().in_flight != count {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_requests_go_by_rank_then_by_search() {
        let queue = Arc::new(SearchQueue::new(1));
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = queue.acquire(queue.turn(SearchRank::Commits)).await;
        let commits = queue.turn(SearchRank::Commits);
        let issues = queue.turn(SearchRank::Issues);
        let involves = queue.turn(SearchRank::PullRequests);
        let reviewed = queue.turn(SearchRank::PullRequests);
        let mut tasks = Vec::new();
        for (turn, name) in [
            (commits, "commits"),
            (issues, "issues"),
            (reviewed, "reviewed p1"),
            (involves, "involves p2"),
            (involves, "involves p3"),
        ] {
            tasks.push(request(&queue, turn, name, &order));
            settle().await;
        }
        drop(held);
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            [
                "involves p2",
                "involves p3",
                "reviewed p1",
                "issues",
                "commits"
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_stops_waiting_lets_the_next_one_go() {
        let queue = Arc::new(SearchQueue::new(1));
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = queue.acquire(queue.turn(SearchRank::Commits)).await;
        let first = request(
            &queue,
            queue.turn(SearchRank::PullRequests),
            "first",
            &order,
        );
        settle().await;
        let second = request(&queue, queue.turn(SearchRank::Issues), "second", &order);
        settle().await;
        first.abort();
        drop(held);
        second.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["second"]);
        assert_eq!(queue.state().in_flight, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn two_requests_go_at_once_until_the_queue_is_narrowed() {
        let queue = Arc::new(SearchQueue::new(2));
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = queue.acquire(queue.turn(SearchRank::Commits)).await;
        let second = queue.acquire(queue.turn(SearchRank::Commits)).await;
        let third = request(&queue, queue.turn(SearchRank::Issues), "third", &order);
        let fourth = request(&queue, queue.turn(SearchRank::Issues), "fourth", &order);
        settle().await;
        assert!(order.lock().unwrap().is_empty());

        queue.narrow();
        drop(first);
        settle().await;
        // One search is still in flight: the width is now one.
        assert!(order.lock().unwrap().is_empty());
        drop(second);
        settle().await;
        assert_eq!(*order.lock().unwrap(), ["third"]);
        assert_eq!(queue.state().in_flight, 1);
        third.await.unwrap();
        fourth.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["third", "fourth"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wide_queue_keeps_priority_when_each_slot_frees() {
        let queue = Arc::new(SearchQueue::new(2));
        let order = Arc::new(Mutex::new(Vec::new()));
        let first = queue.acquire(queue.turn(SearchRank::Commits)).await;
        let second = queue.acquire(queue.turn(SearchRank::Commits)).await;
        let commits = queue.turn(SearchRank::Commits);
        let issues = queue.turn(SearchRank::Issues);
        let involves = queue.turn(SearchRank::PullRequests);
        let reviewed = queue.turn(SearchRank::PullRequests);
        let tasks = [
            request(&queue, commits, "commits", &order),
            request(&queue, issues, "issues", &order),
            request(&queue, involves, "involves", &order),
            request(&queue, reviewed, "reviewed", &order),
        ];
        wait_for_waiters(&queue, tasks.len()).await;

        drop(first);
        wait_for_in_flight(&queue, 2).await;
        drop(second);
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            ["involves", "reviewed", "issues", "commits"]
        );
    }
}
