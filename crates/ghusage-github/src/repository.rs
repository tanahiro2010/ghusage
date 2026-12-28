//! Repository metadata by owner and name (GraphQL).

use ghusage_core::model::Repository;
use serde_json::{Value, json};

use crate::ApiError;
use crate::gql::{self, GqlRepository, errors_by_alias, is_fatal};
use crate::http::{GraphqlError, Transport};
use crate::queries;

pub(crate) async fn fetch(t: &Transport, owner: &str, name: &str) -> Result<Repository, ApiError> {
    let resp = t
        .graphql(
            &queries::repository(),
            json!({ "owner": owner, "name": name }),
        )
        .await?;
    let repo_value = resp.data.as_ref().and_then(|d| d.get("repository"));
    read(owner, name, repo_value, &resp.errors)
}

/// Repositories per batched query.
pub(crate) const BATCH: usize = 20;

/// Fetches repositories in queries of up to [`BATCH`], with results in the
/// order of `repos`.
pub(crate) async fn fetch_many(
    t: &Transport,
    repos: &[(&str, &str)],
) -> Vec<Result<Repository, ApiError>> {
    let batches = repos.chunks(BATCH).map(|b| fetch_batch(t, b));
    futures::future::join_all(batches)
        .await
        .into_iter()
        .flatten()
        .collect()
}

async fn fetch_batch(t: &Transport, repos: &[(&str, &str)]) -> Vec<Result<Repository, ApiError>> {
    if let [(owner, name)] = repos {
        return vec![fetch(t, owner, name).await];
    }
    let mut vars = serde_json::Map::new();
    for (i, (owner, name)) in repos.iter().enumerate() {
        vars.insert(format!("o{i}"), json!(owner));
        vars.insert(format!("n{i}"), json!(name));
    }
    let resp = match t
        .graphql(&queries::repositories(repos.len()), Value::Object(vars))
        .await
    {
        Ok(r) => r,
        Err(e) if is_fatal(&e) => return repos.iter().map(|_| Err(e.clone())).collect(),
        // Nothing is known about any of them: ask for each on its own.
        Err(_) => return fetch_each(t, repos).await,
    };
    let Some(errors) = errors_by_alias(resp.errors, repos.len()) else {
        // An error that may belong to any of them.
        return fetch_each(t, repos).await;
    };
    let data = resp.data.as_ref();
    let mut out = Vec::with_capacity(repos.len());
    for (i, ((owner, name), errors)) in repos.iter().zip(errors).enumerate() {
        let repo_value = data.and_then(|d| d.get(format!("r{i}")));
        let returned = repo_value.is_some_and(|v| !v.is_null());
        out.push(if !returned && errors.is_empty() {
            // Left out without a reason: ask for it on its own.
            fetch(t, owner, name).await
        } else {
            read(owner, name, repo_value, &errors)
        });
    }
    out
}

async fn fetch_each(t: &Transport, repos: &[(&str, &str)]) -> Vec<Result<Repository, ApiError>> {
    futures::future::join_all(repos.iter().map(|(owner, name)| fetch(t, owner, name))).await
}

fn read(
    owner: &str,
    name: &str,
    repo_value: Option<&Value>,
    errors: &[GraphqlError],
) -> Result<Repository, ApiError> {
    let Some(repo_value) = repo_value.filter(|v| !v.is_null()) else {
        return Err(gql::failure(errors, &format!("repository {owner}/{name}")));
    };
    gql::from_value::<GqlRepository>(Some(repo_value)).to_repository()
}
