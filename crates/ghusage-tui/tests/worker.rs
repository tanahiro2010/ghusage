//! Reports are computed on a worker thread: the UI keeps responding while
//! they are computed, and results made stale by a reload or a newer request
//! are thrown away.

#[expect(
    dead_code,
    reason = "Shared fixtures are compiled separately for each integration test target, and this target uses only a subset."
)]
mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use ghusage_app::report::{self, QueryContext, ReportKind};
use ghusage_app::session::{Session, SessionConfig};
use ghusage_core::metrics::{CommitDateBasis, Dataset, Filter};
use ghusage_core::model::Subject;
use ghusage_core::time::Zone;
use ghusage_github::{Credentials, Secret, TokenSource};
use ghusage_storage::{Store, WriteBatch};
use ghusage_tui::app::{Screen, TimeRange};
use ghusage_tui::source::{DataSource, MemorySource, SystemInfo};
use ratatui::crossterm::event::KeyCode;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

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

    for k in ['3', '4', 'j', '?', '?', '8', '2'] {
        let t = Instant::now();
        app.handle_key(key(k));
        app.poll_results();
        drop(render(&app, 120, 30));
        assert!(
            t.elapsed() < Duration::from_millis(50),
            "key {k} took {:?}",
            t.elapsed()
        );
    }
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
