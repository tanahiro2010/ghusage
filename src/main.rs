//! Command-line entry point for ghusage.

mod cli;
mod progress;
mod render;

use std::fmt::Write as _;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use ghusage_app::commit::CommitSource;
use ghusage_app::consent::NoNetworkReason;
use ghusage_app::freshness::{NotFetched, NotFetchedReason};
use ghusage_app::gate::{self, Access, AccountChange, Withheld};
use ghusage_app::report::{self, QueryContext, ReportKind};
use ghusage_app::session::{Session, SessionConfig};
use ghusage_app::sync::{LineCountFetch, SyncReport};
use ghusage_app::{AppError, Result, commands, csv_out, exit};
use ghusage_core::coverage::CoverageStatus;
use ghusage_core::metrics::{
    CommitDateBasis, Filter, Ownership, Participation, PrSort, VisibilityFilter,
};
use ghusage_core::model::{EventType, PrState};
use ghusage_core::time::{Granularity, Period, Zone, resolve_period};
use ghusage_github::{ApiStats, ApiUsage, RateLimitSnapshot};
use jiff::{SignedDuration, Timestamp};

use cli::{AuthCommand, CacheCommand, Cli, Command, ConsentCommand, Format, GlobalArgs};
use render::Style;

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            // Help and version go to stdout with success; usage errors exit 2.
            let code = if e.use_stderr() {
                exit::INVALID_ARGS
            } else {
                0
            };
            drop(e.print());
            return ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX));
        }
    };
    init_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: cannot start runtime: {e}");
            return ExitCode::from(u8::try_from(exit::GENERAL).unwrap_or(u8::MAX));
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX)),
        Err(e) => {
            eprintln!("error: {}", clean(&e));
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(u8::MAX))
        }
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("GHUSAGE_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    drop(
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .try_init(),
    );
}

fn style(g: &GlobalArgs, stream_is_tty: bool) -> Style {
    let no_color_env = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    Style {
        color: stream_is_tty && !g.no_color && !no_color_env,
    }
}

fn session_config(g: &GlobalArgs) -> SessionConfig {
    SessionConfig {
        data_dir: g.data_dir.clone(),
        no_cache: g.no_cache,
        offline: g.offline,
        user: g.user.clone(),
        token_file: g.token_file.clone(),
        public_only: g.public_only,
        client: ghusage_github::ClientConfig {
            api_budget: g.api_budget.unwrap_or_default(),
            ..ghusage_app::session::client_config(g.jobs as usize)
        },
        ..SessionConfig::default()
    }
}

/// Asks on the terminal: the notice on stderr, the answer from stdin.
struct TerminalPrompt;

impl gate::Prompt for TerminalPrompt {
    fn confirm(&mut self, notice: &gate::Notice) -> bool {
        gate::ask(
            notice,
            &mut std::io::stderr().lock(),
            &mut std::io::stdin().lock(),
        )
    }
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// What a run would sync: the period, `--full`, and the zone that decides
/// its dates.
type SyncScope<'a> = Option<(Period, bool, &'a Zone)>;

/// Decides whether this run may contact GitHub; see [`gate::authorize`].
fn authorize(g: &GlobalArgs, cfg: &mut SessionConfig, sync: SyncScope<'_>) -> Result<Access> {
    let env = |name: &str| std::env::var(name).ok();
    let cached = cfg.clone();
    let large_sync = || match sync {
        Some((period, full, zone)) => ghusage_app::large_sync::check(&cached, period, full, zone),
        None => Ok(None),
    };
    let ctx = gate::RunContext {
        yes: g.yes,
        interactive: interactive(),
        env: &env,
        large_sync: &large_sync,
    };
    gate::authorize(cfg, &ctx, &mut TerminalPrompt, Timestamp::now())
}

/// The account change behind `e`, when the token now belongs to another
/// account than the one consent was given for.
fn account_change(e: &AppError) -> Option<AccountChange> {
    match e {
        AppError::AccountChanged { consented, current } => Some(AccountChange {
            consented: consented.clone(),
            current: current.clone(),
        }),
        _ => None,
    }
}

/// Asks again after an account change; whether to retry.
fn ask_again(cfg: &mut SessionConfig, change: AccountChange) -> Result<bool> {
    let access = gate::reconfirm(
        cfg,
        change,
        interactive(),
        &mut TerminalPrompt,
        Timestamp::now(),
    )?;
    Ok(access == Access::Granted)
}

/// Opens a session like [`Session::open`]; `Err(Withheld)` when the token's
/// account changed and the user did not allow the new one.
async fn open_session(cfg: &mut SessionConfig) -> Result<std::result::Result<Session, Withheld>> {
    loop {
        match Session::open(cfg.clone()).await {
            Err(e) => match account_change(&e) {
                Some(change) if ask_again(cfg, change.clone())? => {}
                Some(change) => return Ok(Err(Withheld::AccountRefused(change))),
                None => return Err(e),
            },
            Ok(s) => return Ok(Ok(s)),
        }
    }
}

/// Opens the cache without syncing, for the reason in `withheld`.
/// Fails with [`exit::NO_CONSENT`] when nothing is cached.
async fn cached_session(mut cfg: SessionConfig, withheld: &Withheld) -> Result<Session> {
    cfg.offline = true;
    let nothing_cached = || AppError::NoConsent(withheld.message(" and nothing is cached"));
    let s = match Session::open(cfg).await {
        Ok(s) => s,
        Err(AppError::Other(_)) => return Err(nothing_cached()),
        Err(e) => return Err(e),
    };
    if s.coverage()?.is_empty() {
        return Err(nothing_cached());
    }
    eprintln!("note: {}", withheld.message("; showing cached data"));
    Ok(s)
}

fn filter(g: &GlobalArgs) -> Filter {
    Filter {
        repositories: g.repos.clone(),
        owners: g.owners.clone(),
        visibility: g.visibility.map(|v| match v {
            cli::VisibilityArg::Public => VisibilityFilter::Public,
            cli::VisibilityArg::Private => VisibilityFilter::Private,
        }),
        ownership: g.ownership.map(|o| match o {
            cli::OwnershipArg::Owned => Ownership::Owned,
            cli::OwnershipArg::External => Ownership::External,
        }),
    }
}

const fn commit_basis(g: &GlobalArgs) -> CommitDateBasis {
    match g.commit_date {
        cli::CommitDateArg::Committer => CommitDateBasis::Committer,
        cli::CommitDateArg::Author => CommitDateBasis::Author,
    }
}

const fn default_since(cmd: &Command) -> &'static str {
    match cmd {
        Command::Weekly => "8w",
        Command::Monthly => "6m",
        Command::Yearly => "3y",
        Command::Sync(_) | Command::Tui => "30d",
        _ => "7d",
    }
}

fn period(g: &GlobalArgs, cmd: &Command, zone: &Zone) -> Result<Period> {
    Ok(resolve_period(
        g.since.as_deref(),
        g.until.as_deref(),
        default_since(cmd),
        zone,
        Timestamp::now(),
    )?)
}

/// Text from errors, which may quote GitHub responses, made safe for the
/// terminal.
fn clean(e: &dyn std::fmt::Display) -> String {
    ghusage_core::sanitize::sanitize_line(&e.to_string())
}

fn print_stdout(s: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        // A closed pipe (e.g. `| head`) is not an error.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(AppError::Other(format!("cannot write output: {e}"))),
    }
}

fn to_json<T: serde::Serialize>(v: &T) -> Result<String> {
    serde_json::to_string_pretty(v)
        .map(|s| s + "\n")
        .map_err(|e| AppError::Other(e.to_string()))
}

/// The command as typed, for messages.
const fn command_name(cmd: &Command) -> &'static str {
    match cmd {
        Command::Overview => "overview",
        Command::Daily => "daily",
        Command::Weekly => "weekly",
        Command::Monthly => "monthly",
        Command::Yearly => "yearly",
        Command::Repos => "repos",
        Command::Prs(_) => "prs",
        Command::Reviews => "reviews",
        Command::Comments => "comments",
        Command::Issues => "issues",
        Command::Commits => "commits",
        Command::Pr(_) => "pr",
        Command::Commit(_) => "commit",
        Command::Tui => "tui",
        Command::Sync(_) => "sync",
        Command::Doctor => "doctor",
        Command::Auth {
            command: AuthCommand::Status,
        } => "auth status",
        Command::Cache {
            command: CacheCommand::Status,
        } => "cache status",
        Command::Cache {
            command: CacheCommand::Clear,
        } => "cache clear",
        Command::Consent { command: None } => "consent",
        Command::Consent {
            command: Some(ConsentCommand::Revoke { .. }),
        } => "consent revoke",
    }
}

/// Global options that were given but that `cmd` does not use.
fn unused_options(g: &GlobalArgs, cmd: &Command) -> Vec<&'static str> {
    // Reports and the TUI use everything; sync uses the period only.
    let (period, filters) = match cmd {
        Command::Sync(_) => (true, false),
        Command::Pr(_)
        | Command::Commit(_)
        | Command::Doctor
        | Command::Auth { .. }
        | Command::Cache { .. }
        | Command::Consent { .. } => (false, false),
        _ => (true, true),
    };
    let mut unused = Vec::new();
    if !period {
        if g.since.is_some() {
            unused.push("--since");
        }
        if g.until.is_some() {
            unused.push("--until");
        }
    }
    if !filters {
        if !g.repos.is_empty() {
            unused.push("--repo");
        }
        if !g.owners.is_empty() {
            unused.push("--owner");
        }
        if g.visibility.is_some() {
            unused.push("--visibility");
        }
        if g.ownership.is_some() {
            unused.push("--ownership");
        }
        if g.commit_date != cli::CommitDateArg::Committer {
            unused.push("--commit-date");
        }
    }
    unused
}

async fn run(cli: Cli) -> Result<i32> {
    let g = cli.global.clone();
    let cmd = cli.command.unwrap_or(Command::Overview);
    for option in unused_options(&g, &cmd) {
        eprintln!(
            "warning: {option} has no effect on `{}`",
            command_name(&cmd)
        );
    }
    if g.format == Format::Csv
        && matches!(
            cmd,
            Command::Sync(_)
                | Command::Doctor
                | Command::Auth { .. }
                | Command::Cache { .. }
                | Command::Consent { .. }
                | Command::Tui
                | Command::Commit(_)
        )
    {
        return Err(AppError::InvalidArgs(
            "--format csv is not available for this command; use table or json".into(),
        ));
    }
    if g.format == Format::Markdown
        && !matches!(
            cmd,
            Command::Overview
                | Command::Daily
                | Command::Weekly
                | Command::Monthly
                | Command::Yearly
                | Command::Repos
        )
    {
        return Err(AppError::InvalidArgs(
            "--format markdown is available for overview, daily, weekly, monthly, yearly and repos"
                .into(),
        ));
    }
    let zone = Zone::resolve(g.timezone.as_deref())?;
    match cmd {
        Command::Overview => report_cmd(&g, &cmd, zone, ReportKind::Overview, false).await,
        Command::Daily => {
            report_cmd(
                &g,
                &cmd,
                zone,
                ReportKind::Breakdown(Granularity::Day),
                false,
            )
            .await
        }
        Command::Weekly => {
            report_cmd(
                &g,
                &cmd,
                zone,
                ReportKind::Breakdown(Granularity::Week),
                false,
            )
            .await
        }
        Command::Monthly => {
            report_cmd(
                &g,
                &cmd,
                zone,
                ReportKind::Breakdown(Granularity::Month),
                false,
            )
            .await
        }
        Command::Yearly => {
            report_cmd(
                &g,
                &cmd,
                zone,
                ReportKind::Breakdown(Granularity::Year),
                false,
            )
            .await
        }
        Command::Repos => report_cmd(&g, &cmd, zone, ReportKind::Repositories, false).await,
        Command::Reviews => report_cmd(&g, &cmd, zone, ReportKind::Reviews, false).await,
        Command::Comments => report_cmd(&g, &cmd, zone, ReportKind::Comments, false).await,
        Command::Issues => report_cmd(&g, &cmd, zone, ReportKind::Issues, false).await,
        Command::Commits => report_cmd(&g, &cmd, zone, ReportKind::Commits, false).await,
        Command::Prs(ref a) => {
            let kind = ReportKind::PullRequests {
                participation: if a.all_participants {
                    Participation::All
                } else {
                    Participation::Subject
                },
                state: a.state.map(|s| match s {
                    cli::StateArg::Open => PrState::Open,
                    cli::StateArg::Closed => PrState::Closed,
                    cli::StateArg::Merged => PrState::Merged,
                }),
                sort: match a.sort {
                    cli::SortArg::Activity => PrSort::Activity,
                    cli::SortArg::Comments => PrSort::Comments,
                    cli::SortArg::Reviews => PrSort::Reviews,
                    cli::SortArg::Created => PrSort::Created,
                    cli::SortArg::Updated => PrSort::Updated,
                },
            };
            report_cmd(&g, &cmd, zone, kind, a.details).await
        }
        Command::Pr(ref a) => pr_cmd(&g, a, zone).await,
        Command::Commit(ref a) => commit_cmd(&g, a, zone).await,
        Command::Sync(ref a) => sync_cmd(&g, &cmd, zone, a.full, a.diff_stats).await,
        Command::Tui => tui_cmd(&g, &cmd, zone).await,
        Command::Doctor => doctor_cmd(&g, zone).await,
        Command::Auth {
            command: AuthCommand::Status,
        } => auth_status_cmd(&g).await,
        Command::Cache { command } => cache_cmd(&g, command, zone),
        Command::Consent { command } => consent_cmd(&g, command),
    }
}

/// Opens a session and fills gaps for `period` unless offline. Returns the
/// period to report: an unfinished period ends at the sync, and when the cache
/// was synced within `--max-age`, at that sync instead of fetching the last few
/// minutes again.
/// Without consent, it shows the cache without syncing. The third value says
/// why nothing was fetched, when nothing was.
async fn prepared_session(
    g: &GlobalArgs,
    period: Period,
    zone: Zone,
) -> Result<(Session, Period, Option<NotFetchedReason>)> {
    let mut cfg = session_config(g);
    let mut withheld = match authorize(g, &mut cfg, Some((period, false, &zone)))? {
        Access::Denied(NoNetworkReason::NoConsent) => Some(Withheld::NoConsent),
        Access::LargeSyncRefused(large) => Some(Withheld::LargeSync(large)),
        _ => None,
    };
    let usage = count_usage(&mut cfg);
    let synced = async {
        loop {
            if let Some(withheld) = withheld.take() {
                return Ok(Err(withheld));
            }
            match Box::pin(synced_session(g, cfg.clone(), period, &zone)).await {
                Err(e) => match account_change(&e) {
                    Some(change) if ask_again(&mut cfg, change.clone())? => {}
                    Some(change) => withheld = Some(Withheld::AccountRefused(change)),
                    None => return Err(e),
                },
                Ok(done) => return Ok(Ok(done)),
            }
        }
    };
    let synced = synced.await;
    if matches!(synced, Ok(Err(Withheld::AccountRefused(_)))) {
        print_failed_usage(&usage.stats(), &usage.rate_limits());
    }
    match report_failed_usage(&usage, synced)? {
        Ok((s, shown, not_fetched)) => Ok((s, shown, not_fetched)),
        Err(withheld) => {
            let s = cached_session(cfg, &withheld).await?;
            Ok((s, period, Some(withheld.reason())))
        }
    }
}

async fn synced_session(
    g: &GlobalArgs,
    cfg: SessionConfig,
    period: Period,
    zone: &Zone,
) -> Result<(Session, Period, Option<NotFetchedReason>)> {
    // A remembered viewer is checked at the same time as the sync starts;
    // when nothing is synced, it is checked before the cache is shown.
    let mut s = Session::open_deferred(cfg).await?;
    s.set_line_counts(line_counts_while_syncing(g, false));
    let mut shown = period;
    let not_fetched = loop {
        if s.is_offline() || !s.needs_sync(period)? {
            if s.is_unconfirmed() {
                s.confirm_subject().await?;
                continue;
            }
            break Some(if s.offline_state().reason.is_some() {
                NotFetchedReason::Unreachable
            } else if s.is_offline() {
                NotFetchedReason::Offline
            } else {
                NotFetchedReason::AlreadySynced
            });
        }
        let now = Timestamp::now();
        let max_age =
            SignedDuration::from_secs(i64::try_from(g.max_age.as_secs()).unwrap_or(i64::MAX));
        if let Some(until) = s.synced_until(period)?
            && until < period.end
            && until.duration_until(now) <= max_age
        {
            if s.is_unconfirmed() {
                s.confirm_subject().await?;
                continue;
            }
            let mins = until.duration_until(now).as_secs() / 60;
            eprintln!(
                "note: showing data synced {} ago (up to {}); use --max-age 0 to fetch the latest",
                if mins < 1 {
                    "less than a minute".to_string()
                } else {
                    format!("{mins} min")
                },
                zone.format(until, "%Y-%m-%d %H:%M")
            );
            shown = Period::new(period.start, until)?;
            break Some(NotFetchedReason::RecentlySynced);
        }
        let progress = progress::Progress::start(s.api_activity());
        let mut synced = s
            .sync(period, false, g.jobs as usize, &|p| {
                progress.update(p);
            })
            .await;
        let counted = match &mut synced {
            Ok(r) => match r.take_line_counts() {
                Some(counted) => Some(counted),
                None if auto_diff_stats(g, &s)? => {
                    Some(s.fetch_line_counts(period, &|p| progress.update(p)).await)
                }
                None => None,
            },
            Err(_) => None,
        };
        drop(progress);
        let mut failed = Some(NotFetchedReason::SyncFailed);
        match synced {
            Ok(mut r) => {
                if !r.fetched_nothing() {
                    failed = None;
                }
                update_api_stats(&mut r, &s);
                let rejected = matches!(
                    counted,
                    Some(Err(AppError::AuthRejected(_) | AppError::Auth(_)))
                );
                // A rejected report prints the usage as failed instead.
                if !rejected {
                    eprintln!("{}", api_usage(&r));
                }
                // Failed phases first: they must not be hidden behind the
                // failures of single pull requests or issues.
                let single = r.failures.iter().filter(|f| !r.failed_phases.contains(f));
                for f in r.failed_phases.iter().chain(single.take(5)) {
                    eprintln!("warning: {}", ghusage_core::sanitize::sanitize_line(f));
                }
                match counted {
                    Some(Err(e @ (AppError::AuthRejected(_) | AppError::Auth(_)))) => {
                        return Err(e);
                    }
                    Some(Err(e)) => eprintln!("warning: line counts not fetched: {}", clean(&e)),
                    _ => {}
                }
                // Time that has not happened yet is not missing: an unfinished
                // period ends where this sync saw it, as when it is reused.
                if let Some(until) = s.synced_until(period)?
                    && now <= until
                    && until < period.end
                {
                    shown = Period::new(period.start, until)?;
                }
            }
            Err(
                e @ (AppError::AuthRejected(_)
                | AppError::Auth(_)
                | AppError::AccountChanged { .. }),
            ) => return Err(e),
            // The sync failed before the account was checked (for example
            // another sync holds the lock): check it now, then show the
            // cache as for any failed sync. A failed check fails the report.
            // When the token belongs to another account, decide again
            // whether that account needs a sync.
            Err(e) if s.is_unconfirmed() => {
                if s.confirm_subject().await? {
                    continue;
                }
                print_failed_usage(&s.api_stats(), &s.rate_limits());
                if s.offline_state().reason.is_none() {
                    eprintln!("warning: sync failed, showing cached data: {}", clean(&e));
                }
            }
            // GitHub turned out to be unreachable; reported below.
            Err(_) if s.offline_state().reason.is_some() => {
                print_failed_usage(&s.api_stats(), &s.rate_limits());
            }
            Err(e) => {
                print_failed_usage(&s.api_stats(), &s.rate_limits());
                eprintln!("warning: sync failed, showing cached data: {}", clean(&e));
            }
        }
        break if s.offline_state().reason.is_some() {
            failed.map(|_| NotFetchedReason::Unreachable)
        } else {
            failed
        };
    };
    if let Some(reason) = &s.offline_state().reason {
        eprintln!(
            "warning: GitHub is not reachable ({}); showing cached data",
            clean(reason)
        );
    }
    Ok((s, shown, not_fetched))
}

/// When a sync fetches line counts while it runs: with `--diff-stats`, and
/// as [`auto_diff_stats`] says when that can be told before the sync. The
/// other cases are left to [`auto_diff_stats`] after the sync.
fn line_counts_while_syncing(g: &GlobalArgs, diff_stats: bool) -> LineCountFetch {
    if diff_stats || (!g.no_diff_stats && ghusage_app::consent::in_ci()) {
        LineCountFetch::Always
    } else if g.no_diff_stats {
        LineCountFetch::Never
    } else {
        LineCountFetch::FirstSync
    }
}

/// Whether a sync also fetches line counts without `--diff-stats`: on the
/// first sync of an account (the sync just run is its only finished one)
/// and in CI, unless `--no-diff-stats` is given.
fn auto_diff_stats(g: &GlobalArgs, s: &Session) -> Result<bool> {
    if g.no_diff_stats {
        return Ok(false);
    }
    Ok(ghusage_app::consent::in_ci() || s.completed_syncs()? <= 1)
}

/// Copies the request totals and remaining quota of the whole session into
/// a sync report.
fn update_api_stats(r: &mut SyncReport, s: &Session) {
    r.api = s.api_stats();
    r.rate_limits = s.rate_limits();
}

/// One line saying what a sync sent, what is left of each rate limit, and
/// whether the sync was complete.
fn api_usage(r: &SyncReport) -> String {
    usage_line(&r.api, &r.rate_limits, &r.status)
}

/// [`api_usage`] for a sync that failed, when it sent any request.
fn print_failed_usage(api: &ApiStats, limits: &[RateLimitSnapshot]) {
    if api.requests > 0 {
        eprintln!("{}", usage_line(api, limits, "failed"));
    }
}

/// Counts every request of the sessions opened with `cfg` in one place, so
/// that a failed sync can report them whichever step failed.
fn count_usage(cfg: &mut SessionConfig) -> Arc<ApiUsage> {
    let usage = Arc::new(ApiUsage::default());
    cfg.client.usage = Some(Arc::clone(&usage));
    usage
}

fn report_failed_usage<T>(usage: &ApiUsage, result: Result<T>) -> Result<T> {
    if result.is_err() {
        print_failed_usage(&usage.stats(), &usage.rate_limits());
    }
    result
}

fn usage_line(api: &ApiStats, limits: &[RateLimitSnapshot], status: &str) -> String {
    let mut o = format!(
        "API usage: {} requests (core {}, search {}, GraphQL {} using {} points)",
        api.requests,
        api.core_requests,
        api.search_requests,
        api.graphql_requests,
        api.graphql_points
    );
    if !limits.is_empty() {
        let left: Vec<String> = limits
            .iter()
            .map(|l| format!("{} {}/{}", l.resource, l.remaining, l.limit))
            .collect();
        let _ = write!(o, "; remaining: {}", left.join(", "));
    }
    let _ = write!(o, "; sync {status}");
    o
}

fn require_complete(g: &GlobalArgs, status: CoverageStatus) -> i32 {
    if g.require_complete && !status.is_complete() {
        eprintln!(
            "error: data for the requested period is {} (--require-complete)",
            status.as_str()
        );
        exit::INCOMPLETE
    } else {
        exit::SUCCESS
    }
}

async fn report_cmd(
    g: &GlobalArgs,
    cmd: &Command,
    zone: Zone,
    kind: ReportKind,
    details: bool,
) -> Result<i32> {
    let (s, period, not_fetched) =
        prepared_session(g, period(g, cmd, &zone)?, zone.clone()).await?;
    let ctx = QueryContext {
        period,
        zone,
        filter: filter(g),
        commit_basis: commit_basis(g),
        redact_private: g.format != Format::Table && !g.include_private,
        synced_at: s.last_synced_at()?,
    };
    let ds = s.take_dataset_for(Some(period), &ctx.zone, &ctx.filter)?;
    let mut r = report::build_owned(ds, &ctx, kind);
    r.not_fetched_from_github = not_fetched.map(|reason| NotFetched {
        reason,
        last_synced_at: ctx.synced_at,
    });
    let out = match g.format {
        Format::Table => {
            render::report(&r, kind, details, style(g, std::io::stdout().is_terminal()))
        }
        Format::Json => to_json(&r)?,
        Format::Csv => csv_out::report_csv(&r, kind),
        Format::Markdown => render::report_markdown(&r, kind).ok_or_else(|| {
            AppError::InvalidArgs(
                "--format markdown is available for overview, daily, weekly, monthly, yearly and repos".into(),
            )
        })?,
    };
    print_stdout(&out)?;
    // Without consent, the note printed when opening the cache says enough.
    if matches!(
        not_fetched,
        Some(NotFetchedReason::Offline | NotFetchedReason::Unreachable)
    ) && s.is_offline()
        && !r.overall_coverage().is_complete()
        && g.format == Format::Table
    {
        eprintln!("note: offline mode; some of the period has not been synced");
    }
    Ok(require_complete(g, r.overall_coverage()))
}

async fn pr_cmd(g: &GlobalArgs, a: &cli::PrArgs, zone: Zone) -> Result<i32> {
    let Some((owner, name, number)) = ghusage_github::parse_pr_url(&a.url) else {
        return Err(AppError::InvalidArgs(format!(
            "not a pull request URL: {} (expected https://github.com/OWNER/REPO/pull/NUMBER)",
            ghusage_core::sanitize::sanitize_line(&a.url)
        )));
    };
    let mut types = Vec::new();
    for t in &a.event_types {
        if let Some(t) = EventType::parse(t.trim()) {
            types.push(t);
        } else {
            let valid: Vec<&str> = EventType::ALL.iter().map(|t| t.as_str()).collect();
            return Err(AppError::InvalidArgs(format!(
                "unknown event type {t}; valid types: {}",
                valid.join(", ")
            )));
        }
    }
    let (mut s, withheld) = single_item_session(g).await?;
    if let Some(reason) = &s.offline_state().reason {
        eprintln!(
            "warning: GitHub is not reachable ({}); showing cached data",
            clean(reason)
        );
    }
    let loaded = s.load_pr(&owner, &name, number).await;
    let mut not_fetched = single_item_reason(&s, withheld.as_ref());
    let loaded = match loaded {
        Ok(result) => {
            if let Some(error) = result.refresh_error.as_deref() {
                not_fetched = Some(NotFetchedReason::SyncFailed);
                eprintln!(
                    "warning: could not refresh pull request, showing cached data: {}",
                    clean(&error)
                );
            }
            result
        }
        Err(e) => return Err(e),
    };
    let pr_id = loaded.pr_id;
    let Some(pr_id) = pr_id else {
        if let Some(withheld) = withheld {
            return Err(AppError::NoConsent(withheld.message(&format!(
                " and pull request {owner}/{name}#{number} is not cached"
            ))));
        }
        let hint = if s.is_offline() {
            "run without --offline to fetch it; if the repository was renamed, use its current URL"
        } else {
            "it could not be fetched from GitHub"
        };
        return Err(AppError::Other(format!(
            "pull request {owner}/{name}#{number} is not in the cache; {hint}"
        )));
    };
    let ds = s.pr_dataset(&pr_id)?;
    let redact = g.format != Format::Table && !g.include_private;
    let mut r = report::pr_report(&ds, &pr_id, &types, zone, redact)
        .ok_or_else(|| AppError::Other("pull request not found in cache".into()))?;
    r.not_fetched_from_github = not_fetched.map(|reason| NotFetched {
        reason,
        last_synced_at: r.synced_at,
    });
    let out = match g.format {
        Format::Table => render::pr(&r, a.timeline, style(g, std::io::stdout().is_terminal())),
        Format::Json => to_json(&r)?,
        Format::Csv => csv_out::pr_csv(&r),
        Format::Markdown => unreachable!("rejected before the command runs"),
    };
    print_stdout(&out)?;
    Ok(require_complete(g, r.coverage))
}

/// Why a `pr` or `commit` session cannot fetch, when it cannot.
fn single_item_reason(s: &Session, withheld: Option<&Withheld>) -> Option<NotFetchedReason> {
    if let Some(withheld) = withheld {
        Some(withheld.reason())
    } else if s.offline_state().reason.is_some() {
        Some(NotFetchedReason::Unreachable)
    } else {
        s.is_offline().then_some(NotFetchedReason::Offline)
    }
}

/// Opens a session for `pr` and `commit`, and why GitHub was left out when
/// it was; the cache is then read without contacting it.
async fn single_item_session(g: &GlobalArgs) -> Result<(Session, Option<Withheld>)> {
    let mut cfg = session_config(g);
    let withheld = match authorize(g, &mut cfg, None)? {
        Access::Granted => match open_session(&mut cfg).await? {
            Ok(s) => return Ok((s, None)),
            Err(withheld) => Some(withheld),
        },
        Access::Denied(NoNetworkReason::NoConsent) => Some(Withheld::NoConsent),
        Access::Denied(_) | Access::LargeSyncRefused(_) => None,
    };
    cfg.offline = true;
    let s = match (Session::open(cfg).await, &withheld) {
        (Err(AppError::Other(_)), Some(withheld)) => {
            return Err(AppError::NoConsent(
                withheld.message(" and nothing is cached"),
            ));
        }
        (s, _) => s?,
    };
    if let Some(withheld) = &withheld {
        eprintln!("note: {}", withheld.message("; showing cached data"));
    }
    Ok((s, withheld))
}

async fn commit_cmd(g: &GlobalArgs, a: &cli::CommitArgs, zone: Zone) -> Result<i32> {
    let Some(target) = ghusage_app::commit::CommitTarget::parse(&a.reference) else {
        return Err(AppError::InvalidArgs(format!(
            "not a commit: {} (expected OWNER/REPO@SHA or https://github.com/OWNER/REPO/commit/SHA)",
            ghusage_core::sanitize::sanitize_line(&a.reference)
        )));
    };
    let (mut s, withheld) = single_item_session(g).await?;
    if let Some(reason) = &s.offline_state().reason {
        eprintln!(
            "warning: GitHub is not reachable ({}); showing cached data",
            clean(reason)
        );
    }
    let loaded = match (ghusage_app::commit::load(&mut s, &target).await, &withheld) {
        (Err(e), Some(withheld)) if e.is_offline() => {
            return Err(AppError::NoConsent(withheld.message(&format!(
                " and commit {} is not cached",
                ghusage_core::sanitize::sanitize_line(&a.reference)
            ))));
        }
        (loaded, _) => loaded?,
    };
    let redact = g.format != Format::Table && !g.include_private;
    let mut r = ghusage_app::commit::report(&loaded, a.patch, redact);
    if r.source == CommitSource::Cache {
        r.not_fetched_from_github = Some(NotFetched {
            reason: single_item_reason(&s, withheld.as_ref())
                .unwrap_or(NotFetchedReason::AlreadyCached),
            last_synced_at: Some(r.fetched_at),
        });
    }
    let out = match g.format {
        Format::Json => to_json(&r)?,
        _ => render::commit(&r, zone, style(g, std::io::stdout().is_terminal())),
    };
    print_stdout(&out)?;
    Ok(exit::SUCCESS)
}

async fn sync_cmd(
    g: &GlobalArgs,
    cmd: &Command,
    zone: Zone,
    full: bool,
    diff_stats: bool,
) -> Result<i32> {
    if g.offline {
        return Err(AppError::InvalidArgs(
            "sync cannot run with --offline".into(),
        ));
    }
    let period = period(g, cmd, &zone)?;
    let mut cfg = session_config(g);
    match authorize(g, &mut cfg, Some((period, full, &zone)))? {
        Access::Granted => {}
        Access::LargeSyncRefused(large) => {
            return Err(AppError::NoConsent(Withheld::LargeSync(large).message("")));
        }
        Access::Denied(_) => return Err(AppError::NoConsent(gate::not_contacted(""))),
    }
    let usage = count_usage(&mut cfg);
    let synced = async {
        loop {
            match Box::pin(run_sync(g, cfg.clone(), period, full, diff_stats)).await {
                Err(e) => match account_change(&e) {
                    Some(change) if ask_again(&mut cfg, change.clone())? => {}
                    _ => return Err(e),
                },
                Ok(done) => return Ok(done),
            }
        }
    };
    let (s, mut r) = report_failed_usage(&usage, synced.await)?;
    update_api_stats(&mut r, &s);
    eprintln!("{}", api_usage(&r));
    let out = if g.format == Format::Json {
        if !g.include_private {
            let public = s.public_repository_names()?;
            for f in &mut r.failures {
                *f = report::scrub_names(f, &public);
            }
            for c in &mut r.coverage {
                if let Some(reason) = &c.reason {
                    c.reason = Some(report::scrub_names(reason, &public));
                }
            }
            for f in &mut r.failed_phases {
                *f = report::scrub_names(f, &public);
            }
        }
        to_json(&r)?
    } else {
        let mut o = format!(
            "Synced {} for {} → {}\n  commits found: {}\n  pull requests found: {} (fetched {}, unchanged {})\n  issues found: {} (fetched {}, unchanged {})\n  API requests: {} (retries {}, {} ms)\n",
            ghusage_core::sanitize::sanitize_line(&s.identity().login),
            zone.format(period.start, "%Y-%m-%d %H:%M"),
            zone.format(period.end, "%Y-%m-%d %H:%M"),
            r.commits_found,
            r.pull_requests_found,
            r.pull_requests_fetched,
            r.pull_requests_unchanged,
            r.issues_found,
            r.issues_fetched,
            r.issues_unchanged,
            r.api.requests,
            r.api.retries,
            r.api.total_api_time_ms,
        );
        let _ = writeln!(o, "  status: {}", r.status);
        if let Some(d) = &r.diff_stats {
            let _ = writeln!(
                o,
                "  line counts: {} commits (already known {}, fetched {}, unavailable {})",
                d.commits, d.already_known, d.fetched, d.unavailable
            );
        }
        for f in &r.failures {
            let _ = writeln!(
                o,
                "  incomplete: {}",
                ghusage_core::sanitize::sanitize_line(f)
            );
        }
        o
    };
    print_stdout(&out)?;
    // The other phases still ran, so this is not an error, but it must not
    // go unnoticed either (JSON output on stdout may not be read by a person).
    for f in &r.failed_phases {
        eprintln!("warning: {}", ghusage_core::sanitize::sanitize_line(f));
    }
    let status = if r.is_complete() {
        CoverageStatus::Complete
    } else {
        CoverageStatus::Partial
    };
    if !r.is_complete() && !g.require_complete {
        // A partially failed sync is an API error unless the caller asked
        // for the stricter incompleteness code.
        return Ok(exit::API);
    }
    Ok(require_complete(g, status))
}

async fn run_sync(
    g: &GlobalArgs,
    cfg: SessionConfig,
    period: Period,
    full: bool,
    diff_stats: bool,
) -> Result<(Session, SyncReport)> {
    let mut s = Session::open_deferred(cfg).await?;
    if let Some(error) = s.offline_error() {
        return Err(error);
    }
    s.set_line_counts(line_counts_while_syncing(g, diff_stats));
    let progress = progress::Progress::start(s.api_activity());
    let synced = s
        .sync(period, full, g.jobs as usize, &|p| {
            progress.update(p);
        })
        .await;
    let synced = match synced {
        Ok(r) => Box::pin(add_line_counts(g, &mut s, r, period, diff_stats, &progress)).await,
        Err(e) => Err(e),
    };
    drop(progress);
    Ok((s, synced?))
}

/// Adds the line counts fetched during the sync to `r`, or fetches them
/// now when only the finished sync tells whether to.
async fn add_line_counts(
    g: &GlobalArgs,
    s: &mut Session,
    mut r: SyncReport,
    period: Period,
    diff_stats: bool,
    progress: &progress::Progress,
) -> Result<SyncReport> {
    let counted = match r.take_line_counts() {
        Some(counted) => counted,
        None if diff_stats || auto_diff_stats(g, s)? => {
            s.fetch_line_counts(period, &|p| progress.update(p)).await
        }
        None => return Ok(r),
    };
    match counted {
        Ok(c) => {
            r.diff_stats = Some(c);
            update_api_stats(&mut r, s);
            Ok(r)
        }
        Err(e) if diff_stats || matches!(e, AppError::AuthRejected(_) | AppError::Auth(_)) => {
            Err(e)
        }
        // Fetched by default; a failure only warns, the sync itself worked.
        Err(e) => {
            eprintln!("warning: line counts not fetched: {}", clean(&e));
            Ok(r)
        }
    }
}

async fn tui_cmd(g: &GlobalArgs, cmd: &Command, zone: Zone) -> Result<i32> {
    let period = period(g, cmd, &zone)?;
    let mut cfg = session_config(g);
    // Asked before the terminal switches to the TUI.
    let access = authorize(g, &mut cfg, Some((period, false, &zone)))?;
    let mut online = access == Access::Granted;
    let mut withheld = match access {
        Access::Denied(NoNetworkReason::NoConsent) => Some(Withheld::NoConsent),
        Access::LargeSyncRefused(large) => Some(Withheld::LargeSync(large)),
        _ => None,
    };
    // Why the background sync will not run, when it will not.
    let mut cache_only = None;
    // The TUI reads from the cache and syncs in the background.
    cfg.offline = true;
    let cached = Session::open(cfg.clone()).await.map(drop);
    // Online once on a first run to resolve the subject, and with a stored
    // consent to check its account before the screen opens, because the
    // background sync cannot ask again.
    if online && (cached.is_err() || cfg.consent.is_some()) {
        let mut online_cfg = cfg.clone();
        online_cfg.offline = false;
        let opened = open_session(&mut online_cfg).await;
        cfg.client.allow_requests = online_cfg.client.allow_requests;
        cfg.consent = online_cfg.consent;
        match opened {
            Ok(Ok(_)) => {}
            Ok(Err(w)) => withheld = Some(w),
            Err(e) if cached.is_ok() => {
                eprintln!("warning: {}; showing cached data", clean(&e));
                online = false;
                cache_only = Some(NotFetchedReason::SyncFailed);
            }
            Err(e) => return Err(e),
        }
    }
    match (cached, &withheld) {
        (Ok(()), Some(w)) => eprintln!("note: {}", w.message("; showing cached data")),
        (Ok(()), None) => {}
        (Err(AppError::Other(_)), Some(w)) => {
            return Err(AppError::NoConsent(w.message(" and nothing is cached")));
        }
        // The online session resolved the subject.
        (Err(_), None) if online => {}
        (Err(e), _) => return Err(e),
    }
    online &= cfg.client.allow_requests;
    let opts = ghusage_tui::TuiOptions {
        period,
        zone,
        filter: filter(g),
        session: cfg,
        background_sync: online,
        not_fetched: withheld.as_ref().map(Withheld::reason).or(cache_only),
        concurrency: g.jobs as usize,
        commit_basis: commit_basis(g),
    };
    match ghusage_tui::run(opts) {
        Ok(()) => Ok(exit::SUCCESS),
        // Cache and session errors keep their own message and exit code.
        Err(ghusage_tui::TuiError::App(e)) => Err(e),
        Err(e @ ghusage_tui::TuiError::Terminal(_)) => Err(AppError::Other(e.to_string())),
    }
}

async fn auth_status_cmd(g: &GlobalArgs) -> Result<i32> {
    if g.offline {
        return Err(AppError::InvalidArgs(
            "auth status cannot run with --offline".into(),
        ));
    }
    let mut cfg = session_config(g);
    if authorize(g, &mut cfg, None)? != Access::Granted {
        return Err(AppError::NoConsent(gate::not_contacted("")));
    }
    let status = loop {
        match commands::auth_status(&cfg).await {
            Err(e) => match account_change(&e) {
                Some(change) if ask_again(&mut cfg, change.clone())? => {}
                _ => return Err(e),
            },
            Ok(status) => break status,
        }
    };
    if g.format == Format::Json {
        #[derive(serde::Serialize)]
        struct Out {
            authenticated: bool,
            source: String,
            login: String,
            id: String,
            scopes: Option<Vec<String>>,
            rate_limit: Option<commands::RateLimit>,
        }
        print_stdout(&to_json(&Out {
            authenticated: true,
            source: status.source,
            login: status.login,
            id: status.id,
            scopes: status.scopes,
            rate_limit: status.rate_limit,
        })?)?;
    } else {
        let mut o = format!(
            "Logged in as {} (credentials from {})\n",
            ghusage_core::sanitize::sanitize_line(&status.login),
            status.source
        );
        if let Some(scopes) = status.scopes {
            let _ = writeln!(o, "  token scopes: {}", scopes.join(", "));
        }
        if let Some(r) = status.rate_limit {
            let _ = writeln!(
                o,
                "  rate limit: core {}/{} (resets {}), search {}/{}, graphql {}/{} (resets {}, {})",
                r.core_remaining,
                r.core_limit,
                r.core_reset.strftime("%Y-%m-%dT%H:%M:%S%.f%:z"),
                r.search_remaining,
                r.search_limit,
                r.graphql_remaining,
                r.graphql_limit,
                r.graphql_reset.strftime("%Y-%m-%dT%H:%M:%S%.f%:z"),
                r.graphql_source.describe()
            );
        }
        print_stdout(&o)?;
    }
    Ok(exit::SUCCESS)
}

fn cache_cmd(g: &GlobalArgs, c: CacheCommand, zone: Zone) -> Result<i32> {
    let cfg = session_config(g);
    match c {
        CacheCommand::Clear => {
            commands::clear_cache(&cfg)?;
            print_stdout("Cache cleared. Credentials were not changed.\n")?;
        }
        CacheCommand::Status => {
            let redact = g.format != Format::Table && !g.include_private;
            let status = commands::cache_status(&cfg, g.user.as_deref(), Timestamp::now(), redact)?;
            if g.format == Format::Json {
                let v = serde_json::json!({
                    "path": status.path,
                    "file_size_bytes": status.file_size_bytes,
                    "schema_version": status.schema_version,
                    "account": status.account,
                    "repositories": status.repositories,
                    "pull_requests": status.pull_requests,
                    "issues": status.issues,
                    "events": status.events,
                    "last_sync": status.last_sync.as_ref().map(|r| serde_json::json!({
                        "started_at": r.started_at,
                        "finished_at": r.finished_at,
                        "status": r.status,
                        "message": r.message,
                    })),
                    "coverage_last_30_days": status.coverage_last_30_days,
                });
                print_stdout(&to_json(&v)?)?;
            } else {
                let style = style(g, std::io::stdout().is_terminal());
                let mut o = format!(
                    "Cache: {}\n  size: {:.1} MiB, schema version {}\n  repositories {}, pull requests {}, issues {}, events {}\n",
                    status
                        .path
                        .as_ref()
                        .map_or_else(|| "(in memory)".into(), |path| path.display().to_string()),
                    status.file_size_bytes as f64 / (1024.0 * 1024.0),
                    status.schema_version,
                    status.repositories,
                    status.pull_requests,
                    status.issues,
                    status.events
                );
                match &status.last_sync {
                    Some(r) => {
                        let _ = writeln!(
                            o,
                            "  last sync: {} ({})",
                            r.finished_at.map_or_else(
                                || "not finished".into(),
                                |t| zone.format(t, "%Y-%m-%d %H:%M")
                            ),
                            r.status
                        );
                    }
                    None => o.push_str("  last sync: never\n"),
                }
                if !status.coverage_last_30_days.is_empty() {
                    o.push_str("Last 30 days:\n");
                    o.push_str(&render::coverage_lines(
                        &status.coverage_last_30_days,
                        status.last_sync.as_ref().and_then(|r| r.finished_at),
                        &zone,
                        style,
                    ));
                }
                print_stdout(&o)?;
            }
        }
    }
    Ok(exit::SUCCESS)
}

async fn doctor_cmd(g: &GlobalArgs, zone: Zone) -> Result<i32> {
    let mut cfg = session_config(g);
    // Missing credentials are reported as a failed check.
    match authorize(g, &mut cfg, None) {
        Ok(_) | Err(AppError::Auth(_)) => {}
        Err(e) => return Err(e),
    }
    let report = commands::doctor_reconfirming(&mut cfg, zone, &mut ask_again).await?;
    if g.format == Format::Json {
        let v = serde_json::json!({
            "ok": report.ok,
            "checks": report.checks.iter().map(|check| serde_json::json!({
                "ok": check.state != commands::DoctorState::Failed,
                "message": check.message,
            })).collect::<Vec<_>>(),
        });
        print_stdout(&to_json(&v)?)?;
    } else {
        let mut o = String::new();
        for check in &report.checks {
            let label = match check.state {
                commands::DoctorState::Passed | commands::DoctorState::Skipped => "ok  ",
                commands::DoctorState::Failed => "FAIL",
            };
            let _ = writeln!(o, "{label} {}", check.message);
        }
        print_stdout(&o)?;
    }
    Ok(report.exit_code)
}

fn consent_cmd(g: &GlobalArgs, command: Option<ConsentCommand>) -> Result<i32> {
    let cfg = session_config(g);
    let mut store = gate::consent_store(&cfg)?;
    if let Some(warning) = store.warning() {
        eprintln!("warning: {}", clean(&warning));
    }
    match command {
        Some(ConsentCommand::Revoke { all: true }) => {
            let n = store.revoke_all()?;
            print_stdout(&format!("Revoked {n} stored consent(s).\n"))?;
        }
        Some(ConsentCommand::Revoke { all: false }) => {
            // Finding the current credentials may run `gh auth token`.
            if g.offline {
                return Err(AppError::InvalidArgs(
                    "consent revoke needs --all with --offline, because finding the current \
                    credentials may run gh"
                        .into(),
                ));
            }
            let key = gate::current_key(&cfg)?;
            let message = if store.revoke(&key)? {
                "Consent revoked"
            } else {
                "No consent was stored"
            };
            print_stdout(&format!(
                "{message} for {} with credentials from {}.\n",
                clean(&key.api_base),
                clean(&key.source)
            ))?;
        }
        None => {
            let current = if g.offline {
                None
            } else {
                gate::current_key(&cfg).ok()
            };
            if g.format == Format::Json {
                let v = serde_json::json!({
                    "path": store.path(),
                    "current": current.as_ref().map(|k| serde_json::json!({
                        "api_base": k.api_base,
                        "source": k.source,
                        "consented": store.entry(k).is_some(),
                    })),
                    "entries": store.entries(),
                });
                print_stdout(&to_json(&v)?)?;
            } else {
                let mut o = format!("Consent file: {}\n", store.path().display());
                if let Some(k) = &current {
                    let state = if store.entry(k).is_some() {
                        "allowed"
                    } else {
                        "not allowed; ghusage asks before contacting GitHub"
                    };
                    let _ = writeln!(
                        o,
                        "  current: {} with credentials from {}: {state}",
                        clean(&k.api_base),
                        clean(&k.source)
                    );
                }
                if store.entries().is_empty() {
                    o.push_str("  no stored consent\n");
                }
                for e in store.entries() {
                    let account = e
                        .account
                        .as_ref()
                        .map_or_else(|| "account not recorded yet".into(), |a| clean(&a.login));
                    let _ = writeln!(
                        o,
                        "  {} with credentials from {}: allowed {} ({account})",
                        clean(&e.key.api_base),
                        clean(&e.key.source),
                        e.consented_at.strftime("%Y-%m-%d %H:%M UTC")
                    );
                }
                print_stdout(&o)?;
            }
        }
    }
    Ok(exit::SUCCESS)
}
