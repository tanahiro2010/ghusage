//! Who merged many pull requests at once, through one small GraphQL query
//! per batch, so that a pull request can be checked before it is fetched in
//! full.

use ghusage_core::model::Actor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::gql::{self, GqlActor};
use crate::http::Transport;
use crate::search::finish;
use crate::{ApiError, Fetched};

/// Pull requests per query. Each is one node lookup with a single field.
pub(crate) const BATCH: usize = 100;

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct MergerNode {
    id: Option<String>,
    merged_by: Option<GqlActor>,
}

/// The merger of each pull request in `ids` that GitHub reports as merged
/// by someone, as `(node id, merger)`. Pull requests that are not merged, or
/// whose merger GitHub does not report, are left out. A pull request GitHub
/// does not return makes the result partial.
pub(crate) async fn fetch(
    t: &Transport,
    ids: &[String],
) -> Result<Fetched<Vec<(String, Actor)>>, ApiError> {
    // Batches run at once; the transport limits how many are in flight.
    let batches =
        futures::future::try_join_all(ids.chunks(BATCH).map(|b| fetch_batch(t, b))).await?;
    let mut mergers = Vec::new();
    let mut missing = 0;
    for (found, not_returned) in batches {
        mergers.extend(found);
        missing += not_returned;
    }
    let reasons = if missing > 0 {
        vec![format!(
            "could not check who merged {missing} pull request(s)"
        )]
    } else {
        Vec::new()
    };
    Ok(finish(mergers, reasons))
}

/// One query for up to [`BATCH`] pull requests: the mergers found and how
/// many pull requests were not returned.
async fn fetch_batch(
    t: &Transport,
    ids: &[String],
) -> Result<(Vec<(String, Actor)>, usize), ApiError> {
    let resp = t
        .graphql(
            &crate::queries::pull_request_mergers(),
            json!({ "ids": ids }),
        )
        .await?;
    let Some(nodes) = resp
        .data
        .as_ref()
        .and_then(|d| d.get("nodes"))
        .and_then(Value::as_array)
    else {
        return Err(gql::failure(&resp.errors, "pull request mergers"));
    };
    let mut mergers = Vec::new();
    let mut returned = 0;
    for node in nodes {
        let Ok(node) = serde_json::from_value::<MergerNode>(node.clone()) else {
            continue;
        };
        let Some(id) = node.id else {
            continue;
        };
        if !ids.contains(&id) {
            continue;
        }
        returned += 1;
        if let Some(merger) = node.merged_by {
            mergers.push((id, merger.actor()));
        }
    }
    Ok((mergers, ids.len().saturating_sub(returned)))
}

#[cfg(test)]
mod tests {
    use ghusage_core::coverage::CoverageStatus;

    use super::*;

    #[test]
    fn query_asks_only_for_the_merger() {
        let q = crate::queries::pull_request_mergers();
        assert!(q.starts_with("query PullRequestMergers($ids: [ID!]!) {\n  rateLimit { cost }\n"));
        assert!(q.contains("... on PullRequest { id mergedBy { ...ActorFields } }"));
        assert!(!q.contains("commits"));
    }

    #[test]
    fn partial_when_some_are_not_returned() {
        let f: Fetched<Vec<(String, Actor)>> = finish(Vec::new(), vec!["x".into()]);
        assert_eq!(f.status, CoverageStatus::Partial);
    }
}
