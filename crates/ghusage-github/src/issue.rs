//! Issue fetching and normalization.

use std::collections::HashSet;

use ghusage_core::coverage::CoverageStatus;
use ghusage_core::model::{ActivityEvent, EventId, EventMeta, EventType, Issue, Source};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::gql::{
    self, Connection, GqlActor, GqlRepository, actor_of, errors_by_alias, is_fatal, time,
};
use crate::http::{GraphqlError, Transport};
use crate::pull_request::TimelineNode;
use crate::queries;
use crate::{ApiError, IssueBundle};

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct GqlIssue {
    #[serde(rename = "__typename")]
    typename: Option<String>,
    id: Option<String>,
    number: Option<u64>,
    title: Option<String>,
    url: Option<String>,
    state: Option<String>,
    created_at: Option<String>,
    closed_at: Option<String>,
    author: Option<GqlActor>,
    timeline_items: Option<Connection>,
}

pub(crate) async fn fetch(
    t: &Transport,
    owner: &str,
    name: &str,
    number: u64,
) -> Result<IssueBundle, ApiError> {
    let resp = t
        .graphql(
            &queries::issue(),
            json!({ "owner": owner, "name": name, "number": number }),
        )
        .await?;
    let repo_value = resp.data.as_ref().and_then(|d| d.get("repository"));
    read(t, owner, name, number, repo_value, &resp.errors).await
}

/// Issues per batched query. An issue query is small (one page of up to
/// 100 timeline items), so more fit in one query than pull requests do.
pub(crate) const BATCH: usize = 10;

/// Fetches issues in queries of up to [`BATCH`], with results in the order
/// of `issues`. Later timeline pages are fetched per issue as in [`fetch`].
pub(crate) async fn fetch_many(
    t: &Transport,
    issues: &[(&str, &str, u64)],
) -> Vec<Result<IssueBundle, ApiError>> {
    let batches = issues.chunks(BATCH).map(|b| fetch_batch(t, b));
    futures::future::join_all(batches)
        .await
        .into_iter()
        .flatten()
        .collect()
}

async fn fetch_batch(
    t: &Transport,
    issues: &[(&str, &str, u64)],
) -> Vec<Result<IssueBundle, ApiError>> {
    if let [(owner, name, number)] = issues {
        return vec![fetch(t, owner, name, *number).await];
    }
    let mut vars = serde_json::Map::new();
    for (i, (owner, name, number)) in issues.iter().enumerate() {
        vars.insert(format!("o{i}"), json!(owner));
        vars.insert(format!("n{i}"), json!(name));
        vars.insert(format!("k{i}"), json!(number));
    }
    let resp = match t
        .graphql(&queries::issues(issues.len()), Value::Object(vars))
        .await
    {
        Ok(r) => r,
        Err(e) if is_fatal(&e) => return issues.iter().map(|_| Err(e.clone())).collect(),
        // Nothing is known about any of them: ask for each on its own.
        Err(_) => return fetch_each(t, issues).await,
    };
    let Some(errors) = errors_by_alias(resp.errors, issues.len()) else {
        // An error that may belong to any of them.
        return fetch_each(t, issues).await;
    };
    let data = resp.data.as_ref();
    let fetches =
        issues
            .iter()
            .zip(errors)
            .enumerate()
            .map(|(i, ((owner, name, number), errors))| {
                let repo_value = data.and_then(|d| d.get(format!("r{i}")));
                async move {
                    let returned = repo_value
                        .and_then(|r| r.get("issueOrPullRequest"))
                        .is_some_and(|v| !v.is_null());
                    if !returned && errors.is_empty() {
                        // Left out without a reason: ask for it on its own.
                        return fetch(t, owner, name, *number).await;
                    }
                    read(t, owner, name, *number, repo_value, &errors).await
                }
            });
    futures::future::join_all(fetches).await
}

async fn fetch_each(
    t: &Transport,
    issues: &[(&str, &str, u64)],
) -> Vec<Result<IssueBundle, ApiError>> {
    futures::future::join_all(
        issues
            .iter()
            .map(|(owner, name, number)| fetch(t, owner, name, *number)),
    )
    .await
}

/// Reads the issue of an issue query's `repository` (or a batch's alias of
/// it), with the errors of that part of the response, and fetches its
/// later timeline pages.
async fn read(
    t: &Transport,
    owner: &str,
    name: &str,
    number: u64,
    repo_value: Option<&Value>,
    errors: &[GraphqlError],
) -> Result<IssueBundle, ApiError> {
    let what = format!("issue {owner}/{name}#{number}");
    let Some(repo_value) = repo_value.filter(|v| !v.is_null()) else {
        return Err(gql::failure(errors, &format!("repository {owner}/{name}")));
    };
    let Some(issue_value) = repo_value
        .get("issueOrPullRequest")
        .filter(|v| !v.is_null())
    else {
        return Err(gql::failure(errors, &what));
    };
    let repository = gql::from_value::<GqlRepository>(Some(repo_value)).to_repository()?;
    let mut issue: GqlIssue = serde_json::from_value(issue_value.clone())
        .map_err(|e| ApiError::InvalidResponse(format!("{what}: {e}")))?;
    match issue.typename.as_deref() {
        Some("Issue") => {}
        Some("PullRequest") => {
            return Err(ApiError::InvalidResponse(format!(
                "{owner}/{name}#{number} is a pull request, not an issue"
            )));
        }
        _ => {
            return Err(ApiError::InvalidResponse(format!(
                "{what}: unexpected object type"
            )));
        }
    }
    let missing = |f: &str| ApiError::InvalidResponse(format!("{what} is missing `{f}`"));
    let id = issue.id.clone().ok_or_else(|| missing("id"))?;
    let created_at = time(&issue.created_at).ok_or_else(|| missing("createdAt"))?;
    let url = issue.url.clone().ok_or_else(|| missing("url"))?;

    let mut complete = errors.is_empty();
    let (nodes, timeline_complete) = collect_timeline(t, &id, issue.timeline_items.take()).await?;
    complete &= timeline_complete;

    let now = Timestamp::now();
    let mut events = vec![ActivityEvent {
        event_id: EventId::issue_created(&id),
        event_type: EventType::IssueOpened,
        actor: actor_of(&issue.author),
        repository_id: repository.id.clone(),
        entity_id: id.clone(),
        parent_pr_id: None,
        occurred_at: created_at,
        observed_at: now,
        source: Source::Graphql,
        url: Some(url.clone()),
        meta: EventMeta::default(),
        coverage: CoverageStatus::Complete,
    }];
    let (timeline_events, parsed_complete) =
        issue_timeline_events(nodes, &id, &repository.id, &url, now);
    complete &= parsed_complete;
    events.extend(timeline_events);
    let status = if complete {
        CoverageStatus::Complete
    } else {
        CoverageStatus::Partial
    };
    let mut seen = HashSet::new();
    events.retain(|e| seen.insert(e.event_id.clone()));
    for e in &mut events {
        e.coverage = if e.event_type == EventType::IssueOpened {
            CoverageStatus::Complete
        } else {
            status
        };
    }
    events.sort_by(|a, b| {
        (a.occurred_at, a.event_type.sort_rank(), &a.event_id).cmp(&(
            b.occurred_at,
            b.event_type.sort_rank(),
            &b.event_id,
        ))
    });
    let closed_at = time(&issue.closed_at);
    let is_open = match issue.state.as_deref() {
        Some("OPEN") => true,
        Some("CLOSED") => false,
        _ => closed_at.is_none(),
    };
    let repository_id = repository.id.clone();
    Ok(IssueBundle {
        repository,
        issue: Issue {
            id: id.clone(),
            repository_id,
            number: issue.number.unwrap_or(number),
            title: issue.title.clone().unwrap_or_default(),
            url,
            author: actor_of(&issue.author),
            is_open,
            created_at,
            closed_at,
        },
        events,
        status,
    })
}

async fn collect_timeline(
    t: &Transport,
    id: &str,
    initial: Option<Connection>,
) -> Result<(Vec<Value>, bool), ApiError> {
    let Some(mut conn) = initial else {
        return Ok((Vec::new(), false));
    };
    let mut nodes = Vec::new();
    let mut complete = true;
    let mut cursors = HashSet::new();
    loop {
        nodes.extend(conn.nodes.take().unwrap_or_default());
        let cursor = match conn.next_cursor() {
            Ok(None) => break,
            Ok(Some(c)) if cursors.insert(c.clone()) => c,
            _ => {
                complete = false;
                break;
            }
        };
        let resp = match t
            .graphql(
                &queries::issue_timeline_page(),
                json!({ "id": id, "after": cursor }),
            )
            .await
        {
            Ok(r) => r,
            Err(e @ (ApiError::Unauthorized | ApiError::RateLimited { .. })) => return Err(e),
            Err(_) => {
                complete = false;
                break;
            }
        };
        complete &= resp.errors.is_empty();
        if let Some(v) = resp
            .data
            .as_ref()
            .and_then(|d| d.get("node"))
            .and_then(|n| n.get("timelineItems"))
            .filter(|v| !v.is_null())
        {
            conn = gql::from_value(Some(v));
        } else {
            complete = false;
            break;
        }
    }
    Ok((nodes, complete))
}

fn issue_timeline_events(
    nodes: Vec<Value>,
    id: &str,
    repository_id: &str,
    issue_url: &str,
    now: Timestamp,
) -> (Vec<ActivityEvent>, bool) {
    let parsed = Connection {
        page_info: None,
        nodes: Some(nodes),
        total_count: None,
    }
    .parse_nodes::<TimelineNode>();
    let mut complete = parsed.1 == 0;
    let mut events = Vec::new();
    for item in parsed.0 {
        let (Some(ty), Some(node_id), Some(at)) = (
            item.typename.as_deref(),
            item.id.clone(),
            time(&item.created_at),
        ) else {
            complete = false;
            continue;
        };
        let event_type = match ty {
            "ClosedEvent" => EventType::IssueClosed,
            "ReopenedEvent" => EventType::IssueReopened,
            _ => continue,
        };
        events.push(ActivityEvent {
            event_id: EventId::timeline(&node_id),
            event_type,
            actor: actor_of(&item.actor),
            repository_id: repository_id.to_owned(),
            entity_id: id.to_owned(),
            parent_pr_id: None,
            occurred_at: at,
            observed_at: now,
            source: Source::Graphql,
            url: item.url.clone().or_else(|| Some(issue_url.to_owned())),
            meta: EventMeta::default(),
            coverage: CoverageStatus::Complete,
        });
    }
    (events, complete)
}
