//! The JSON shape of event metadata stored in the cache's `meta` column.
//! Caches written by earlier versions must read back unchanged, and new
//! writes must produce the same JSON as before.

use ghusage_core::model::EventMeta;

/// Metadata as earlier versions stored it, one example per kind of event,
/// with keys in the order they were written.
const STORED_METADATA: &[(&str, &str)] = &[
    ("no metadata", "{}"),
    (
        "commit from search",
        r#"{"sha":"0123456789abcdef0123456789abcdef01234567","is_merge_commit":false,"committer":{"id":"U_alice","login":"alice","kind":"user"},"message_headline":"Fix the parser"}"#,
    ),
    (
        "pull request commit",
        r#"{"sha":"89abcdef0123456789abcdef0123456789abcdef","is_merge_commit":true,"committer":{"id":null,"login":"web-flow","kind":"user"},"time_basis":"commit_date","message_headline":"Merge branch 'main' into topic"}"#,
    ),
    (
        "check run",
        r#"{"sha":"abc","check_name":"build (ubuntu-latest)","check_outcome":"failure","check_suite_id":"123456"}"#,
    ),
    (
        "commit status",
        r#"{"sha":"abc","check_name":"ci/lint","check_outcome":"pending"}"#,
    ),
    (
        "review submitted",
        r#"{"review_state":"APPROVED","review_id":"PRR_1"}"#,
    ),
    (
        "review of thread replies",
        r#"{"review_state":"COMMENTED","review_id":"PRR_2","thread_reply_only":true}"#,
    ),
    (
        "review dismissed",
        r#"{"review_state":"CHANGES_REQUESTED","review_id":"PRR_3"}"#,
    ),
    (
        "inline comment",
        r#"{"review_id":"PRR_1","thread_id":"PRRT_1","reply_to":"PRRC_1","edited_at":"2026-03-02T10:00:00Z"}"#,
    ),
    (
        "conversation comment",
        r#"{"edited_at":"2026-03-02T10:00:00.25Z"}"#,
    ),
    ("closed by a merge", r#"{"via_merge":true}"#),
    ("closed", r#"{"via_merge":false}"#),
    ("review requested", r#"{"target":"bob"}"#),
    ("labeled", r#"{"target":"bug"}"#),
    ("force-pushed", r#"{"target":"aaa->bbb"}"#),
    (
        "renamed",
        r#"{"target":"New title","previous_title":"Old title"}"#,
    ),
    (
        "every field",
        r#"{"sha":"abc","author_date":"2026-03-01T09:00:00Z","is_merge_commit":false,"committer":{"id":"U_bob","login":"bob","kind":"bot"},"time_basis":"commit_date","review_state":"PENDING","review_id":"PRR_9","thread_id":"PRRT_9","reply_to":"PRRC_9","check_name":"test","check_outcome":"success","check_suite_id":"9","via_merge":false,"target":"carol","previous_title":"Before","edited_at":"2026-03-02T00:00:00Z","thread_reply_only":true,"removed_observed_at":"2026-03-03T00:00:00.000000001Z","message_headline":"Add tests"}"#,
    ),
];

#[test]
fn stored_metadata_reads_and_writes_back_unchanged() {
    for (kind, stored) in STORED_METADATA {
        let meta: EventMeta = serde_json::from_str(stored).unwrap();
        let written = serde_json::to_string(&meta).unwrap();
        assert_eq!(&written, stored, "{kind}");
    }
}

#[test]
fn unknown_keys_in_stored_metadata_are_ignored() {
    let meta: EventMeta = serde_json::from_str(r#"{"future_field":1,"sha":"abc"}"#).unwrap();
    assert_eq!(serde_json::to_string(&meta).unwrap(), r#"{"sha":"abc"}"#);
}

mod written_by_the_store {
    use ghusage_core::coverage::CoverageStatus;
    use ghusage_core::model::{
        ActivityEvent, Actor, ActorKind, CheckOutcome, EventId, EventMeta, EventType, Repository,
        ReviewState, Source, Subject, Visibility,
    };
    use ghusage_storage::{Store, WriteBatch};
    use jiff::Timestamp;

    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn alice() -> Actor {
        Actor::new(Some("U_alice".into()), Some("alice".into()), Some("User"))
    }

    fn event(id: &str, event_type: EventType, meta: EventMeta) -> ActivityEvent {
        ActivityEvent {
            event_id: EventId(id.into()),
            event_type,
            actor: alice(),
            repository_id: "R1".into(),
            entity_id: id.into(),
            parent_pr_id: None,
            occurred_at: t("2026-03-01T10:00:00Z"),
            observed_at: t("2026-03-05T00:00:00Z"),
            source: Source::Graphql,
            url: None,
            meta,
            coverage: CoverageStatus::Complete,
        }
    }

    /// Events of each kind with their metadata set the way sync sets it,
    /// and the JSON the cache stored for them before. The commit author
    /// date has its own column and is not part of the JSON.
    fn events_and_stored_json() -> Vec<(ActivityEvent, &'static str)> {
        let mut commit = EventMeta::default();
        commit.set_sha(Some("abc".into()));
        commit.set_author_date(Some(t("2026-03-01T09:00:00Z")));
        commit.is_merge_commit = Some(false);
        commit.set_committer(Some(alice()));
        commit.set_time_basis(Some("commit_date".into()));
        commit.set_message_headline(Some("Fix the parser".into()));

        let mut check = EventMeta::default();
        check.check_outcome = Some(CheckOutcome::Failure);
        check.set_sha(Some("abc".into()));
        check.set_check_name(Some("build".into()));
        check.set_check_suite_id(Some("42".into()));

        let mut review = EventMeta::default();
        review.review_state = Some(ReviewState::ChangesRequested);
        review.set_review_id(Some("PRR_1".into()));

        let mut inline = EventMeta::default();
        inline.set_review_id(Some("PRR_1".into()));
        inline.set_thread_id(Some("PRRT_1".into()));
        inline.set_reply_to(Some("PRRC_1".into()));
        inline.set_edited_at(Some(t("2026-03-02T10:00:00Z")));

        let mut closed = EventMeta::default();
        closed.via_merge = Some(false);

        let mut renamed = EventMeta::default();
        renamed.set_previous_title(Some("Old title".into()));
        renamed.set_target(Some("New title".into()));

        vec![
            (
                event("commit", EventType::CommitAuthored, commit),
                r#"{"sha":"abc","is_merge_commit":false,"committer":{"id":"U_alice","login":"alice","kind":"user"},"time_basis":"commit_date","message_headline":"Fix the parser"}"#,
            ),
            (
                event("check", EventType::CheckRun, check),
                r#"{"sha":"abc","check_name":"build","check_outcome":"failure","check_suite_id":"42"}"#,
            ),
            (
                event("review", EventType::ReviewSubmitted, review),
                r#"{"review_state":"CHANGES_REQUESTED","review_id":"PRR_1"}"#,
            ),
            (
                event("inline", EventType::InlineComment, inline),
                r#"{"review_id":"PRR_1","thread_id":"PRRT_1","reply_to":"PRRC_1","edited_at":"2026-03-02T10:00:00Z"}"#,
            ),
            (
                event("closed", EventType::PrClosed, closed),
                r#"{"via_merge":false}"#,
            ),
            (
                event("renamed", EventType::Renamed, renamed),
                r#"{"target":"New title","previous_title":"Old title"}"#,
            ),
            (
                event("opened", EventType::PrOpened, EventMeta::default()),
                "{}",
            ),
        ]
    }

    #[test]
    fn stored_json_matches_earlier_versions_and_reads_back() {
        let expected = events_and_stored_json();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ghusage.db");
        let mut store = Store::open(&path).unwrap();
        store
            .apply(&WriteBatch {
                account: "alice".into(),
                repositories: vec![Repository {
                    id: "R1".into(),
                    owner: "alice".into(),
                    name: "tool".into(),
                    owner_kind: ActorKind::User,
                    visibility: Visibility::Public,
                    is_fork: false,
                    viewer_permission: Some("ADMIN".into()),
                    accessible: true,
                    url: None,
                }],
                events: expected.iter().map(|(e, _)| e.clone()).collect(),
                ..Default::default()
            })
            .unwrap();

        let conn = rusqlite::Connection::open(&path).unwrap();
        for (event, json) in &expected {
            let stored: String = conn
                .query_row(
                    "SELECT meta FROM activity_events WHERE event_id = ?1",
                    [&event.event_id.0],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(&stored, json, "{}", event.event_id);
        }

        let subject = Subject {
            id: Some("U_alice".into()),
            login: "alice".into(),
        };
        let ds = store.load_dataset(&subject, true, None).unwrap();
        for (event, _) in &expected {
            let loaded = ds
                .events
                .iter()
                .find(|e| e.event_id == event.event_id)
                .unwrap_or_else(|| panic!("{} not loaded", event.event_id));
            assert_eq!(loaded.meta, event.meta, "{}", event.event_id);
        }
    }
}
