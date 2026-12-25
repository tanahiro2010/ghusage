//! How a dataset collapses copies of one event and orders its events.

use crate::common::*;
use ghusage_core::metrics;
use ghusage_core::model::*;

fn copy(e: &ActivityEvent, source: Source, observed_at: &str, url: &str) -> ActivityEvent {
    let mut c = e.clone();
    c.source = source;
    c.observed_at = utc(observed_at);
    c.url = Some(url.into());
    c
}

fn kept(events: Vec<ActivityEvent>) -> Vec<ActivityEvent> {
    dataset(vec![], vec![], vec![], events).events
}

#[test]
fn duplicate_event_keeps_the_most_recently_observed_copy() {
    let base = commit("R_tool", "abc", me(), "2026-11-01T15:00:00Z");
    let events = vec![
        copy(&base, Source::Rest, "2027-06-02T00:00:00Z", "middle"),
        copy(&base, Source::Graphql, "2027-06-03T00:00:00Z", "newest"),
        copy(&base, Source::Search, "2027-06-01T00:00:00Z", "oldest"),
    ];
    let kept = kept(events.clone());
    assert_eq!(kept, vec![events[1].clone()]);
}

#[test]
fn duplicate_event_observed_at_the_same_time_keeps_the_greatest_source_name() {
    let base = commit("R_tool", "abc", me(), "2026-11-01T15:00:00Z");
    // Source names order as "graphql" < "rest" < "search".
    let events = vec![
        copy(&base, Source::Rest, OBSERVED, "rest"),
        copy(&base, Source::Search, OBSERVED, "search"),
        copy(&base, Source::Graphql, OBSERVED, "graphql"),
    ];
    let kept = kept(events.clone());
    assert_eq!(kept, vec![events[1].clone()]);
}

#[test]
fn duplicate_event_with_an_equal_observation_keeps_the_first_copy() {
    let base = commit("R_tool", "abc", me(), "2026-11-01T15:00:00Z");
    let events = vec![
        copy(&base, Source::Rest, "2027-06-01T00:00:00Z", "older"),
        copy(&base, Source::Rest, "2027-06-02T00:00:00Z", "first"),
        copy(&base, Source::Rest, "2027-06-02T00:00:00Z", "second"),
        copy(&base, Source::Rest, "2027-06-02T00:00:00Z", "third"),
    ];
    let kept = kept(events.clone());
    assert_eq!(kept, vec![events[1].clone()]);
}

#[test]
fn events_are_unique_and_in_sort_events_order() {
    let same_time = "2026-11-02T10:00:00Z";
    let opened = event(
        EventId("pr-opened:P1".into()),
        EventType::PrOpened,
        me(),
        "R_tool",
        Some("P1"),
        utc(same_time),
    );
    let merged = event(
        EventId("pr-merged:P1".into()),
        EventType::PrMerged,
        me(),
        "R_tool",
        Some("P1"),
        utc(same_time),
    );
    let commits: Vec<ActivityEvent> = ["c3", "a1", "b2", "d4"]
        .iter()
        .map(|sha| commit("R_tool", sha, me(), same_time))
        .collect();
    let earlier = commit("R_tool", "e5", me(), "2026-11-01T00:00:00Z");
    let later = commit("R_tool", "f6", me(), "2026-11-03T00:00:00Z");
    let mut events = vec![later.clone(), merged.clone()];
    events.extend(commits.iter().cloned());
    events.extend([
        copy(&commits[2], Source::Search, "2027-06-02T00:00:00Z", "newer"),
        opened.clone(),
        earlier.clone(),
        copy(&later, Source::Graphql, OBSERVED, "same"),
        copy(&merged, Source::Graphql, "2026-12-01T00:00:00Z", "older"),
    ]);

    let kept = kept(events);

    let mut expected = vec![
        later,
        merged,
        commits[0].clone(),
        commits[1].clone(),
        copy(&commits[2], Source::Search, "2027-06-02T00:00:00Z", "newer"),
        commits[3].clone(),
        opened,
        earlier,
    ];
    metrics::sort_events(&mut expected);
    assert_eq!(kept, expected);
    let ids: Vec<&str> = kept.iter().map(|e| e.event_id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "commit:R_tool:e5",
            "pr-opened:P1",
            "commit:R_tool:a1",
            "commit:R_tool:b2",
            "commit:R_tool:c3",
            "commit:R_tool:d4",
            "pr-merged:P1",
            "commit:R_tool:f6",
        ]
    );
}
