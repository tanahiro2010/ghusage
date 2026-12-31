//! Reports are computed on a worker thread: the UI keeps responding while
//! they are computed, and results made stale by a reload or a newer request
//! are thrown away.

#[expect(
    dead_code,
    reason = "Shared fixtures are compiled separately for each integration test target, and this target uses only a subset."
)]
mod common;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};

use common::*;
use ghusage_app::commit::{self, CommitTarget};
use ghusage_app::report::{self, QueryContext, ReportKind};
use ghusage_app::session::{Session, SessionConfig};
use ghusage_core::metrics::{CommitDateBasis, Dataset, Filter, VisibilityFilter};
use ghusage_core::model::Subject;
use ghusage_core::time::{Period, Zone, resolve_period};
use ghusage_github::{Credentials, Secret, TokenSource};
use ghusage_storage::{Store, WriteBatch};
use ghusage_tui::app::{Screen, TimeRange};
use ghusage_tui::source::{DataSource, MemorySource, SessionSource, SystemInfo};
use ratatui::crossterm::event::KeyCode;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FULL_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// A cache whose period reads wait until the test lets them through.
struct GatedSource {
    data: Arc<Mutex<Dataset>>,
    gate: Mutex<Receiver<()>>,
    started: Mutex<Sender<()>>,
}

impl DataSource for GatedSource {
    fn dataset(&self, _ctx: &QueryContext) -> Result<Dataset, String> {
        let snapshot = self.data.lock().unwrap().clone();
        let _ = self.started.lock().unwrap().send(());
        let _ = self.gate.lock().unwrap().recv();
        Ok(snapshot)
    }
    fn pr_dataset(&self, _pr_id: &str) -> Result<Dataset, String> {
        Ok(self.data.lock().unwrap().clone())
    }
    fn system_info(&self) -> SystemInfo {
        SystemInfo {
            login: "alice".into(),
            ..SystemInfo::default()
        }
    }
}

struct Gate {
    data: Arc<Mutex<Dataset>>,
    open: Sender<()>,
    started: Receiver<()>,
}

struct CountingSource {
    data: Arc<Mutex<Dataset>>,
    loads: Arc<AtomicUsize>,
    invalidations: Arc<AtomicUsize>,
}

struct SwitchingSource {
    data: Arc<Mutex<Dataset>>,
    system: Arc<Mutex<SystemInfo>>,
    loads: Arc<AtomicUsize>,
}

impl DataSource for SwitchingSource {
    fn dataset(&self, _ctx: &QueryContext) -> Result<Dataset, String> {
        self.loads.fetch_add(1, Ordering::Relaxed);
        Ok(self.data.lock().unwrap().clone())
    }

    fn pr_dataset(&self, _pr_id: &str) -> Result<Dataset, String> {
        Ok(self.data.lock().unwrap().clone())
    }

    fn system_info(&self) -> SystemInfo {
        self.system.lock().unwrap().clone()
    }
}

impl DataSource for CountingSource {
    fn dataset(&self, _ctx: &QueryContext) -> Result<Dataset, String> {
        self.loads.fetch_add(1, Ordering::Relaxed);
        Ok(self.data.lock().unwrap().clone())
    }

    fn invalidate_dataset(&self) {
        self.invalidations.fetch_add(1, Ordering::Relaxed);
    }

    fn pr_dataset(&self, _pr_id: &str) -> Result<Dataset, String> {
        Ok(self.data.lock().unwrap().clone())
    }

    fn system_info(&self) -> SystemInfo {
        SystemInfo {
            login: "alice".into(),
            ..SystemInfo::default()
        }
    }
}

fn gated() -> (GatedSource, Gate) {
    let data = Arc::new(Mutex::new(dataset()));
    let (open, gate) = mpsc::channel();
    let (started_tx, started) = mpsc::channel();
    (
        GatedSource {
            data: data.clone(),
            gate: Mutex::new(gate),
            started: Mutex::new(started_tx),
        },
        Gate {
            data,
            open,
            started,
        },
    )
}

#[test]
fn ui_responds_and_shows_a_placeholder_while_a_report_is_computed() {
    let (source, gate) = gated();
    let mut app = threaded_app(Box::new(source));
    gate.started.recv().unwrap();
    assert!(app.is_computing());

    let text = screen_text(&app, 120, 30);
    assert!(text.contains("Computing…"), "{text}");
    assert!(text.contains("⧗ computing"), "{text}");

    // The report cannot finish until the gate opens, so a key that waited for
    // it would hang. The watchdog opens the gate to turn a hang into a failure.
    let (finished, watch) = mpsc::channel::<()>();
    let open = gate.open.clone();
    let watchdog = std::thread::spawn(move || {
        let fired = watch.recv_timeout(SETTLE) == Err(RecvTimeoutError::Timeout);
        if fired {
            let _ = open.send(());
        }
        fired
    });
    for k in ['3', '4', 'j', '?', '?', '8', '2'] {
        app.handle_key(key(k));
        app.poll_results();
        drop(render(&app, 120, 30));
        assert!(app.is_computing(), "key {k} waited for the report");
    }
    finished.send(()).unwrap();
    assert!(!watchdog.join().unwrap(), "the UI waited for the report");
    assert_eq!(app.screen, Screen::Overview);

    gate.open.send(()).unwrap();
    assert!(app.settle(SETTLE));
    assert_eq!(app.base_report().unwrap().metrics.commits, 3);
    assert!(!screen_text(&app, 120, 30).contains("Computing"));
}

#[test]
fn results_computed_before_a_reload_are_discarded() {
    let (source, gate) = gated();
    let mut app = threaded_app(Box::new(source));
    // The first computation has read the old data and is waiting.
    gate.started.recv().unwrap();

    // New data arrives in the cache, then the user reloads.
    *gate.data.lock().unwrap() = empty_dataset();
    app.handle_key(key('r'));
    for _ in 0..2 {
        gate.open.send(()).unwrap();
    }
    assert!(app.settle(SETTLE));
    assert_eq!(
        app.report_builds(),
        1,
        "only the report from the reloaded data is used"
    );
    assert_eq!(app.base_report().unwrap().metrics.commits, 0);
}

#[test]
fn superseded_requests_are_skipped_when_cycling_quickly() {
    let (source, gate) = gated();
    let mut app = threaded_app(Box::new(source));
    gate.started.recv().unwrap();

    // Two quick presses while the first report is still being computed.
    app.handle_key(key('t'));
    app.handle_key(key('t'));
    assert_eq!(app.time_range, TimeRange::Last7Days);
    for _ in 0..5 {
        gate.open.send(()).unwrap();
    }
    assert!(app.settle(SETTLE));
    assert_eq!(app.base_report().unwrap().metrics.commits, 1);
    assert_eq!(
        app.dataset_loads(),
        2,
        "the start period and the last 7 days; today was skipped"
    );
}

#[test]
fn background_computation_shows_the_same_numbers_as_inline() {
    let mut threaded = threaded_app(Box::new(MemorySource::new(dataset())));
    let mut inline = app();
    for k in ['1', '2', '3', '4', '5', '6', '7'] {
        threaded.handle_key(key(k));
        inline.handle_key(key(k));
        assert!(threaded.settle(SETTLE));
        assert_eq!(
            threaded.current_report().unwrap().metrics,
            inline.current_report().unwrap().metrics
        );
    }
    assert_eq!(
        threaded.reviews_report().unwrap().reviews_received,
        inline.reviews_report().unwrap().reviews_received
    );
    threaded.handle_key(key('5'));
    threaded.handle_key(code(KeyCode::Enter));
    assert!(threaded.settle(SETTLE));
    assert_eq!(threaded.screen, Screen::PrDetail);
    assert!(threaded.pr_report().is_some());
    threaded.handle_key(code(KeyCode::Enter));
    assert_eq!(threaded.screen, Screen::PrTimeline);
}

#[test]
fn reports_reuse_a_dataset_until_reload_and_reload_invalidates_it() {
    let data = Arc::new(Mutex::new(dataset()));
    let loads = Arc::new(AtomicUsize::new(0));
    let invalidations = Arc::new(AtomicUsize::new(0));
    let source = CountingSource {
        data: data.clone(),
        loads: loads.clone(),
        invalidations: invalidations.clone(),
    };
    let mut app = threaded_app(Box::new(source));
    assert!(app.settle(SETTLE));
    let initial_loads = loads.load(Ordering::Relaxed);
    let initial_invalidations = invalidations.load(Ordering::Relaxed);
    assert!(initial_loads >= 1);

    // These views use the same period and must share the loaded dataset.
    for ch in ['2', '3', '4', '5', '6', '7'] {
        app.handle_key(key(ch));
        assert!(app.settle(SETTLE));
    }
    assert_eq!(loads.load(Ordering::Relaxed), initial_loads);

    *data.lock().unwrap() = empty_dataset();
    app.handle_key(key('r'));
    assert!(app.settle(SETTLE));
    assert_eq!(loads.load(Ordering::Relaxed), initial_loads + 1);
    assert_eq!(
        invalidations.load(Ordering::Relaxed),
        initial_invalidations + 1
    );
    assert_eq!(app.current_report().unwrap().metrics.commits, 0);
}

#[test]
fn changing_the_range_does_not_reuse_the_dataset() {
    let loads = Arc::new(AtomicUsize::new(0));
    let source = CountingSource {
        data: Arc::new(Mutex::new(dataset())),
        loads: loads.clone(),
        invalidations: Arc::new(AtomicUsize::new(0)),
    };
    let mut app = threaded_app(Box::new(source));
    assert!(app.settle(SETTLE));
    app.handle_key(key('t'));
    assert!(app.settle(SETTLE));
    assert_eq!(loads.load(Ordering::Relaxed), 2);
}

#[test]
fn changing_account_does_not_reuse_a_dataset() {
    let data = Arc::new(Mutex::new(dataset()));
    let system = Arc::new(Mutex::new(SystemInfo {
        login: "alice".into(),
        subject_is_viewer: true,
        ..SystemInfo::default()
    }));
    let loads = Arc::new(AtomicUsize::new(0));
    let mut app = threaded_app(Box::new(SwitchingSource {
        data: data.clone(),
        system: system.clone(),
        loads: loads.clone(),
    }));
    assert!(app.settle(SETTLE));
    let initial = loads.load(Ordering::Relaxed);
    let mut other = empty_dataset();
    other.subject.login = "bob".into();
    *data.lock().unwrap() = other;
    system.lock().unwrap().login = "bob".into();
    app.handle_key(key('r'));
    assert!(app.settle(SETTLE));
    assert_eq!(loads.load(Ordering::Relaxed), initial + 1);
    assert_eq!(app.current_report().unwrap().metrics.commits, 0);
}

#[test]
fn changing_filter_or_timezone_does_not_reuse_a_dataset() {
    let data = Arc::new(Mutex::new(dataset()));
    let loads = Arc::new(AtomicUsize::new(0));
    let mut app = threaded_app(Box::new(CountingSource {
        data: data.clone(),
        loads: loads.clone(),
        invalidations: Arc::new(AtomicUsize::new(0)),
    }));
    assert!(app.settle(SETTLE));
    let initial = loads.load(Ordering::Relaxed);
    *data.lock().unwrap() = empty_dataset();
    app.handle_key(key('f'));
    assert!(app.settle(SETTLE));
    assert_eq!(app.current_report().unwrap().metrics.commits, 0);
    assert_eq!(loads.load(Ordering::Relaxed), initial + 1);

    *data.lock().unwrap() = dataset();
    app.zone = Zone::utc();
    app.handle_key(key('2'));
    assert!(app.settle(SETTLE));
    assert_eq!(loads.load(Ordering::Relaxed), initial + 2);
}

fn boundary_dataset() -> Dataset {
    let mut events = Vec::new();
    for (id, repository, at) in [
        ("boundary-public", "R_public", "2026-11-20T16:00:00Z"),
        ("boundary-private", "R_private", "2026-11-20T17:00:00Z"),
        ("inside-public", "R_public", "2026-11-21T01:00:00Z"),
        ("inside-private-1", "R_private", "2026-11-21T02:00:00Z"),
        ("inside-private-2", "R_private", "2026-11-21T03:00:00Z"),
        ("inside-private-3", "R_private", "2026-11-21T04:00:00Z"),
    ] {
        let mut e = event(
            id,
            ghusage_core::model::EventType::CommitAuthored,
            alice(),
            repository,
            None,
            utc(at),
            ghusage_core::model::EventMeta::default(),
        );
        e.meta.set_sha(Some(id.into()));
        events.push(e);
    }
    Dataset::new(
        Subject {
            id: Some("U1".into()),
            login: "alice".into(),
        },
        true,
        vec![
            repo(
                "R_public",
                "alice",
                "public",
                ghusage_core::model::Visibility::Public,
            ),
            repo(
                "R_private",
                "alice",
                "private",
                ghusage_core::model::Visibility::Private,
            ),
        ],
        vec![],
        vec![],
        vec![],
        events,
        vec![],
    )
}

fn today(zone: &Zone) -> Period {
    resolve_period(None, None, "today", zone, now()).unwrap()
}

const fn app_config(period: Period, zone: Zone, filter: Filter) -> ghusage_tui::app::AppConfig {
    ghusage_tui::app::AppConfig {
        period,
        zone,
        filter,
        background_sync: false,
    }
}

#[test]
fn a_real_session_counts_each_timezone_and_filter_selection() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &boundary_dataset());

        let tokyo = zone();
        let utc_zone = Zone::utc();
        let tokyo_period = today(&tokyo);
        let utc_period = today(&utc_zone);
        let session = Session::open(offline_config(dir.path())).await.unwrap();
        let mut app = ghusage_tui::app::App::inline(
            Box::new(SessionSource::new(session)),
            app_config(tokyo_period, tokyo.clone(), Filter::default()),
            Box::new(now),
        );

        app.prepare();
        assert!(app.settle(SETTLE));
        assert_eq!(app.base_report().unwrap().metrics.commits, 6);
        assert_eq!(app.dataset_loads(), 1);

        app.zone = utc_zone.clone();
        app.period = utc_period;
        app.prepare();
        assert!(app.settle(SETTLE));
        assert_eq!(app.base_report().unwrap().metrics.commits, 4);
        assert_eq!(app.dataset_loads(), 2);

        app.filter_preset = ghusage_tui::app::FilterPreset::Public;
        app.prepare();
        assert!(app.settle(SETTLE));
        assert_eq!(app.base_report().unwrap().metrics.commits, 1);
        assert_eq!(app.dataset_loads(), 3);

        app.zone = tokyo.clone();
        app.period = tokyo_period;
        app.prepare();
        assert!(app.settle(SETTLE));
        assert_eq!(app.base_report().unwrap().metrics.commits, 2);
        assert_eq!(app.dataset_loads(), 4);
    });
}

#[test]
fn a_real_session_cli_and_tui_reports_match_warm_and_cold() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &boundary_dataset());
        let ctx = QueryContext {
            period: today(&zone()),
            zone: zone(),
            filter: Filter::default(),
            commit_basis: CommitDateBasis::default(),
            redact_private: false,
            synced_at: None,
        };

        let cli_session = Session::open(offline_config(dir.path())).await.unwrap();
        let cli_data = cli_session
            .take_dataset_for(Some(ctx.period), &ctx.zone, &ctx.filter)
            .unwrap();
        let cli_report = report::build_owned(cli_data, &ctx, ReportKind::Overview);

        let warm_session = Session::open(offline_config(dir.path())).await.unwrap();
        warm_session
            .dataset_for(Some(ctx.period), &ctx.zone, &ctx.filter)
            .unwrap();
        let mut warm = ghusage_tui::app::App::inline(
            Box::new(SessionSource::new(warm_session)),
            app_config(ctx.period, ctx.zone.clone(), ctx.filter.clone()),
            Box::new(now),
        );
        warm.prepare();
        assert!(warm.settle(SETTLE));

        let cold_session = Session::open(offline_config(dir.path())).await.unwrap();
        let mut cold = ghusage_tui::app::App::inline(
            Box::new(SessionSource::new(cold_session)),
            app_config(ctx.period, ctx.zone.clone(), ctx.filter.clone()),
            Box::new(now),
        );
        cold.prepare();
        assert!(cold.settle(SETTLE));

        let warm_report = warm.base_report().unwrap();
        let cold_report = cold.base_report().unwrap();
        assert_eq!(warm_report.metrics, cli_report.metrics);
        assert_eq!(cold_report.metrics, cli_report.metrics);
        assert_eq!(warm_report.metrics, cold_report.metrics);
        assert_eq!(warm.dataset_loads(), 1);
        assert_eq!(cold.dataset_loads(), 1);
    });
}

#[test]
fn a_taken_dataset_is_the_cached_one_not_a_copy() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        write_dataset(&dir.path().join("ghusage.db"), &dataset());
        let session = Session::open(offline_config(dir.path())).await.unwrap();
        let ctx = context(Filter::default());

        let cached = session
            .dataset_for(Some(ctx.period), &ctx.zone, &ctx.filter)
            .unwrap();
        assert_ne!(cached.events.len(), 0);
        let events = cached.events.as_ptr();
        drop(cached);

        let taken = session
            .take_dataset_for(Some(ctx.period), &ctx.zone, &ctx.filter)
            .unwrap();
        assert_eq!(taken.events.as_ptr(), events);

        let reloaded = session
            .dataset_for(Some(ctx.period), &ctx.zone, &ctx.filter)
            .unwrap();
        assert_eq!(Arc::strong_count(&reloaded), 2);
        assert_eq!(reloaded.events, taken.events);
    });
}

fn write_dataset(path: &Path, data: &Dataset) {
    let mut store = Store::open(path).unwrap();
    store
        .apply(&WriteBatch {
            account: data.subject.login.clone(),
            repositories: data.repositories.values().cloned().collect(),
            pull_requests: data.pull_requests.values().cloned().collect(),
            issues: data.issues.values().cloned().collect(),
            threads: data.threads.values().cloned().collect(),
            events: data.events.clone(),
            coverage: data.coverage.clone(),
            ..Default::default()
        })
        .unwrap();
}

fn online_config(dir: &Path, server: &MockServer) -> SessionConfig {
    let mut config = SessionConfig {
        data_dir: Some(dir.to_path_buf()),
        user: Some("alice".into()),
        credentials: Some(Credentials {
            token: Secret::new("test-token"),
            source: TokenSource::GhTokenEnv,
        }),
        ..SessionConfig::default()
    };
    config.client.api_base = server.uri();
    config.client.graphql_url = format!("{}/graphql", server.uri());
    config.client.allow_requests = true;
    config.client.max_attempts = 1;
    config
}

fn offline_config(dir: &Path) -> SessionConfig {
    SessionConfig {
        data_dir: Some(dir.to_path_buf()),
        user: Some("alice".into()),
        offline: true,
        ..SessionConfig::default()
    }
}

fn context(filter: Filter) -> QueryContext {
    QueryContext {
        period: period_30d(),
        zone: zone(),
        filter,
        commit_basis: CommitDateBasis::default(),
        redact_private: false,
        synced_at: None,
    }
}

fn report_for(session: &Session, ctx: &QueryContext) -> report::Report {
    let data = session
        .dataset_for(Some(ctx.period), &ctx.zone, &ctx.filter)
        .unwrap();
    report::build(&data, ctx, ReportKind::Overview)
}

fn line_count_dataset() -> Dataset {
    let mut data = dataset();
    let commit = data
        .events
        .iter_mut()
        .find(|e| e.event_id.as_str() == "c1")
        .unwrap();
    commit.event_id = ghusage_core::model::EventId::commit("R1", FULL_SHA);
    commit.meta.set_sha(Some(FULL_SHA.into()));
    data
}

fn connection(nodes: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "pageInfo": { "hasNextPage": false, "endCursor": null },
        "nodes": nodes
    })
}

fn pull_request_response() -> serde_json::Value {
    serde_json::json!({
        "data": {
            "repository": {
                "id": "R1",
                "name": "parser",
                "url": "https://github.com/alice/parser",
                "visibility": "PUBLIC",
                "isFork": false,
                "viewerPermission": "ADMIN",
                "owner": { "__typename": "User", "login": "alice", "id": "U1" },
                "pullRequest": {
                    "id": "P_new",
                    "number": 2,
                    "title": "パーサーの修正",
                    "url": "https://github.com/alice/parser/pull/1",
                    "state": "MERGED",
                    "isDraft": false,
                    "createdAt": "2026-11-15T01:00:00Z",
                    "updatedAt": "2026-11-15T01:00:00Z",
                    "closedAt": null,
                    "mergedAt": null,
                    "headRefOid": null,
                    "additions": 0,
                    "deletions": 0,
                    "changedFiles": 0,
                    "mergeCommit": null,
                    "author": { "__typename": "User", "login": "alice", "id": "U1" },
                    "mergedBy": null,
                    "headCommit": connection(vec![]),
                    "commits": connection(vec![]),
                    "reviews": connection(vec![serde_json::json!({
                        "id": "PRR_new",
                        "state": "APPROVED",
                        "body": "approved",
                        "submittedAt": "2026-11-15T01:00:00Z",
                        "url": "https://github.com/alice/parser/pull/1#review",
                        "author": { "__typename": "User", "login": "bob", "id": "U2" }
                    })]),
                    "reviewThreads": connection(vec![]),
                    "comments": connection(vec![]),
                    "timelineItems": connection(vec![])
                }
            }
        }
    })
}

fn search_commit(when: jiff::Timestamp) -> serde_json::Value {
    let when = when.to_string();
    serde_json::json!({
        "sha": FULL_SHA,
        "html_url": format!("https://github.com/org/project/commit/{FULL_SHA}"),
        "commit": {
            "message": "add project change",
            "author": { "date": when },
            "committer": { "date": when }
        },
        "author": { "login": "alice", "node_id": "U1", "type": "User" },
        "committer": { "login": "alice", "node_id": "U1", "type": "User" },
        "parents": [{ "sha": "parent" }],
        "repository": {
            "node_id": "R4",
            "name": "project",
            "full_name": "org/project",
            "private": false,
            "visibility": "public",
            "fork": false,
            "html_url": "https://github.com/org/project",
            "owner": { "login": "org", "node_id": "O1", "type": "Organization" },
            "permissions": { "push": true }
        }
    })
}

async fn mount_sync_server(server: &MockServer, period: Period) {
    Mock::given(method("GET"))
        .and(path("/users/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "login": "alice",
            "node_id": "U1",
            "type": "User"
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/users/alice/repos"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "node_id": "R4",
                "name": "project",
                "private": false,
                "visibility": "public",
                "fork": false,
                "html_url": "https://github.com/org/project",
                "owner": { "login": "org", "node_id": "O1", "type": "Organization" },
                "permissions": { "push": true },
                "pushed_at": "2026-11-15T00:00:00Z"
            }])),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/issues"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 0,
            "incomplete_results": false,
            "items": []
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/org/project/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search/commits"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 1,
            "incomplete_results": false,
            "items": [search_commit(period.start + jiff::SignedDuration::from_secs(60))]
        })))
        .mount(server)
        .await;
}

async fn mount_user(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/users/alice"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "login": "alice",
            "node_id": "U1",
            "type": "User"
        })))
        .mount(server)
        .await;
}

#[test]
fn a_real_session_sync_invalidates_cached_report_numbers() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &empty_dataset());
        let server = MockServer::start().await;
        let period = period_30d();
        mount_sync_server(&server, period).await;

        let mut session = Session::open(online_config(dir.path(), &server))
            .await
            .unwrap();
        let ctx = context(Filter::default());
        assert_eq!(report_for(&session, &ctx).metrics.commits, 0);

        session.sync(period, true, 1, &|_| {}).await.unwrap();
        assert_eq!(report_for(&session, &ctx).metrics.commits, 1);
    });
}

#[test]
fn a_real_session_tui_refresh_reads_external_store_writes() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &dataset());
        let session = Session::open(offline_config(dir.path())).await.unwrap();
        let mut app = ghusage_tui::app::App::inline(
            Box::new(SessionSource::new(session)),
            config(false),
            Box::new(now),
        );
        app.prepare();
        assert!(app.settle(SETTLE));
        assert_eq!(app.base_report().unwrap().metrics.commits, 3);

        let mut store = Store::open(&db_path).unwrap();
        store
            .apply(&WriteBatch {
                account: "alice".into(),
                events: vec![event(
                    "c4",
                    ghusage_core::model::EventType::CommitAuthored,
                    alice(),
                    "R1",
                    None,
                    utc("2026-11-19T03:00:00Z"),
                    sha("aaaa4"),
                )],
                ..Default::default()
            })
            .unwrap();

        app.handle_key(key('r'));
        assert!(app.settle(SETTLE));
        assert_eq!(app.base_report().unwrap().metrics.commits, 4);
    });
}

#[test]
fn a_real_session_line_count_fetch_changes_report_numbers() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &line_count_dataset());
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/users/alice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "login": "alice", "node_id": "U1", "type": "User"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains("query CommitLineCounts"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": { "r0": { "c0": { "additions": 7, "deletions": 2 } } }
            })))
            .mount(&server)
            .await;

        let mut session = Session::open(online_config(dir.path(), &server))
            .await
            .unwrap();
        let ctx = context(Filter::default());
        let before = report_for(&session, &ctx);
        assert_eq!(before.metrics.diff_stats.additions, 0);
        session
            .fetch_line_counts(period_30d(), &|_| {})
            .await
            .unwrap();
        let after = report_for(&session, &ctx);
        assert_eq!(after.metrics.diff_stats.additions, 7);
    });
}

#[test]
fn a_real_session_pr_refresh_changes_report_numbers() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &dataset());
        let server = MockServer::start().await;
        mount_user(&server).await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_string_contains("query PullRequestDetail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(pull_request_response()))
            .mount(&server)
            .await;

        let mut session = Session::open(online_config(dir.path(), &server))
            .await
            .unwrap();
        let ctx = context(Filter::default());
        let before = report_for(&session, &ctx);
        assert_eq!(before.metrics.prs_created, 2);
        session.load_pr("alice", "parser", 1).await.unwrap();
        let after = report_for(&session, &ctx);
        assert_eq!(after.metrics.prs_created, 3);
    });
}

#[test]
fn a_real_session_commit_detail_write_changes_report_numbers() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &line_count_dataset());
        let server = MockServer::start().await;
        mount_user(&server).await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/alice/parser/commits/{FULL_SHA}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sha": FULL_SHA,
                "html_url": format!("https://github.com/alice/parser/commit/{FULL_SHA}"),
                "commit": {
                    "message": "add parser change",
                    "author": { "name": "Alice", "date": "2026-11-10T03:00:00Z" },
                    "committer": { "name": "Alice", "date": "2026-11-10T03:00:00Z" }
                },
                "author": { "login": "alice", "node_id": "U1", "type": "User" },
                "committer": { "login": "alice", "node_id": "U1", "type": "User" },
                "parents": [{ "sha": "parent" }],
                "stats": { "total": 9, "additions": 9, "deletions": 0 },
                "files": []
            })))
            .mount(&server)
            .await;

        let mut session = Session::open(online_config(dir.path(), &server))
            .await
            .unwrap();
        let ctx = context(Filter::default());
        assert_eq!(report_for(&session, &ctx).metrics.diff_stats.additions, 0);
        let target = CommitTarget::from_parts("alice/parser", FULL_SHA).unwrap();
        commit::load(&mut session, &target).await.unwrap();
        assert_eq!(report_for(&session, &ctx).metrics.diff_stats.additions, 9);
    });
}

#[test]
fn a_real_session_filter_selection_has_different_report_numbers() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        write_dataset(&db_path, &dataset());
        let session = Session::open(offline_config(dir.path())).await.unwrap();
        let all = report_for(&session, &context(Filter::default()));
        let public = report_for(
            &session,
            &context(Filter {
                visibility: Some(VisibilityFilter::Public),
                ..Default::default()
            }),
        );
        assert_eq!(all.metrics.commits, 3);
        assert_eq!(public.metrics.commits, 2);
    });
}

#[test]
fn a_real_session_reloads_the_report_after_an_account_switch() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ghusage.db");
        let mut store = Store::open(&db_path).unwrap();
        let alice = dataset();
        let mut bob = empty_dataset();
        bob.subject = Subject {
            id: Some("U2".into()),
            login: "bob".into(),
        };
        for data in [&alice, &bob] {
            store
                .apply(&WriteBatch {
                    account: data.subject.login.clone(),
                    repositories: data.repositories.values().cloned().collect(),
                    pull_requests: data.pull_requests.values().cloned().collect(),
                    issues: data.issues.values().cloned().collect(),
                    threads: data.threads.values().cloned().collect(),
                    events: data.events.clone(),
                    coverage: data.coverage.clone(),
                    ..Default::default()
                })
                .unwrap();
        }
        store.set_meta("viewer_login", "alice").unwrap();
        store.set_meta("viewer_id", "U1").unwrap();
        drop(store);

        let server = MockServer::start().await;
        Mock::given(path("/user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "login": "bob", "node_id": "U2" })),
            )
            .mount(&server)
            .await;

        let mut config = SessionConfig {
            data_dir: Some(dir.path().to_path_buf()),
            credentials: Some(Credentials {
                token: Secret::new("test-token"),
                source: TokenSource::GhTokenEnv,
            }),
            ..SessionConfig::default()
        };
        config.client.api_base = server.uri();
        config.client.allow_requests = true;
        config.client.max_attempts = 1;

        let mut session = Session::open_deferred(config).await.unwrap();
        let period = period_30d();
        let context = QueryContext {
            period,
            zone: zone(),
            filter: Filter::default(),
            commit_basis: CommitDateBasis::default(),
            redact_private: false,
            synced_at: None,
        };
        let before = session
            .dataset_for(Some(period), &context.zone, &context.filter)
            .unwrap();
        let before_report = report::build(&before, &context, ReportKind::Overview);
        assert_eq!(before_report.account.login, "alice");
        assert!(before_report.metrics.commits > 0);

        assert!(session.confirm_subject().await.unwrap());
        let after = session
            .dataset_for(Some(period), &context.zone, &context.filter)
            .unwrap();
        let after_report = report::build(&after, &context, ReportKind::Overview);
        assert_eq!(after_report.account.login, "bob");
        assert_eq!(after_report.metrics.commits, 0);
    });
}

#[test]
fn warm_up_computes_other_screens_in_the_background() {
    let mut app = threaded_app(Box::new(MemorySource::new(dataset())));
    assert!(app.settle(SETTLE));
    assert!(app.warm_up());
    assert!(app.settle(SETTLE));
    let builds = app.report_builds();
    for k in ['1', '2', '3', '4', '5', '6', '7', '8'] {
        app.handle_key(key(k));
        assert!(!app.is_computing(), "screen {k} was precomputed");
    }
    assert_eq!(app.report_builds(), builds);
}
