//! The status bar says when what it shows was not fetched from GitHub.

use crate::common::*;
use ghusage_app::freshness::NotFetchedReason;
use ghusage_tui::background::SyncMsg;

const NOTICE: &str = "Not fetched from GitHub!";

fn status(app: &ghusage_tui::app::App) -> String {
    render(app, 160, 20).pop().unwrap()
}

fn finished(not_fetched: Option<NotFetchedReason>) -> SyncMsg {
    SyncMsg::Finished {
        complete: true,
        failures: Vec::new(),
        summary: "success".into(),
        not_fetched,
    }
}

#[test]
fn an_offline_ui_says_so() {
    let app = app_with(dataset(), false);
    let s = status(&app);
    assert!(
        s.contains(&format!("{NOTICE} (--offline; last sync:")),
        "{s}"
    );
}

#[test]
fn a_finished_sync_removes_the_notice_unless_it_fetched_nothing() {
    let mut app = app_with(dataset(), true);
    assert!(status(&app).contains("sync not finished"));

    app.on_sync(finished(None));
    assert!(!status(&app).contains(NOTICE), "{}", status(&app));
    // A later failure does not undo what was fetched.
    app.on_sync(SyncMsg::Failed("connection reset".into()));
    assert!(!status(&app).contains(NOTICE), "{}", status(&app));

    app.on_sync(finished(Some(NotFetchedReason::AlreadySynced)));
    assert!(status(&app).contains("period already synced"));
}

#[test]
fn a_failed_sync_says_why_nothing_was_fetched() {
    let mut app = app_with(dataset(), true);
    app.on_sync(SyncMsg::Started { auth: None });
    app.on_sync(SyncMsg::Unreachable);
    app.on_sync(SyncMsg::Failed("cannot sync in offline mode".into()));
    assert!(status(&app).contains("GitHub is not reachable"));

    let mut app = app_with(dataset(), true);
    app.on_sync(SyncMsg::Started { auth: None });
    app.on_sync(SyncMsg::Failed("boom".into()));
    assert!(status(&app).contains("sync failed;"), "{}", status(&app));
}

#[test]
fn a_narrow_status_bar_shortens_the_notice_and_keeps_messages() {
    let mut app = app_with(dataset(), true);
    app.on_sync(SyncMsg::Started { auth: None });
    app.on_sync(SyncMsg::Failed("boom".into()));
    for width in [80, 100, 120] {
        let s = render(&app, width, 20).pop().unwrap();
        assert!(s.to_lowercase().contains("not fetched"), "{width}: {s}");
        assert!(s.contains("! sync failed: boom"), "{width}: {s}");
    }
}
