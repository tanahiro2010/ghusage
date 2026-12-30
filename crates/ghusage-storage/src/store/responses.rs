/// Stored responses not reused for this long are deleted.
const HTTP_RESPONSE_MAX_AGE: Duration = Duration::from_hours(7 * 24);
/// Most bytes of stored response bodies kept; the least recently used go
/// first.
const HTTP_RESPONSE_MAX_BYTES: i64 = 32 * 1024 * 1024;

/// A REST response kept to be reused through a conditional request.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredHttpResponse {
    /// The full request URL.
    pub url: String,
    /// The `ETag` returned with the body.
    pub etag: Option<String>,
    /// The `Last-Modified` returned with the body.
    pub last_modified: Option<String>,
    /// The response body.
    pub body: Vec<u8>,
    /// SHA-256 of the body, lowercase hex.
    pub body_sha256: String,
}

impl std::fmt::Debug for StoredHttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The URL and body can name private repositories.
        f.debug_struct("StoredHttpResponse")
            .field("bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

/// Changes to the stored responses of one credential and `Accept` header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpResponseChanges {
    /// Responses to store, replacing any stored for the same URL.
    pub stored: Vec<StoredHttpResponse>,
    /// URLs whose stored response was reused.
    pub reused: Vec<String>,
    /// URLs whose stored response must be deleted.
    pub removed: Vec<String>,
}

impl Store {
    /// The stored responses of `credential` (a fingerprint, never a token)
    /// for `accept`. Rows that cannot be read are left out.
    pub fn http_responses(
        &self,
        credential: &str,
        accept: &str,
    ) -> Result<Vec<StoredHttpResponse>> {
        self.read_http_responses(
            "SELECT url, etag, last_modified, body, body_sha256 FROM http_responses \
             WHERE credential = ?1 AND accept = ?2",
            params![credential, accept],
        )
    }

    /// The stored response of `credential` for `accept` and `url`, when
    /// there is one that can be read.
    pub fn http_response(
        &self,
        credential: &str,
        accept: &str,
        url: &str,
    ) -> Result<Option<StoredHttpResponse>> {
        let rows = self.read_http_responses(
            "SELECT url, etag, last_modified, body, body_sha256 FROM http_responses \
             WHERE credential = ?1 AND accept = ?2 AND url = ?3",
            params![credential, accept, url],
        )?;
        Ok(rows.into_iter().next())
    }

    fn read_http_responses(
        &self,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<StoredHttpResponse>> {
        (|| {
            let mut stmt = self.conn.prepare_cached(sql)?;
            let rows = stmt.query_map(params, |r| {
                Ok(StoredHttpResponse {
                    url: r.get(0)?,
                    etag: r.get(1)?,
                    last_modified: r.get(2)?,
                    body: r.get(3)?,
                    body_sha256: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                match row {
                    Ok(row) => out.push(row),
                    Err(e @ rusqlite::Error::SqliteFailure(..)) => return Err(e.into()),
                    Err(_) => {}
                }
            }
            Ok(out)
        })()
        .map_err(classify)
    }

    /// Applies `changes` to the stored responses of `credential` and
    /// `accept`, then deletes responses (of any credential) not reused
    /// since `now` minus seven days, and the least recently used ones over
    /// 32 MiB of bodies.
    pub fn save_http_responses(
        &mut self,
        credential: &str,
        accept: &str,
        changes: &HttpResponseChanges,
        now: Timestamp,
    ) -> Result<()> {
        (|| {
            let tx = self.conn.transaction()?;
            let at = secs(now);
            for url in &changes.removed {
                tx.execute(
                    "DELETE FROM http_responses WHERE credential = ?1 AND accept = ?2 AND url = ?3",
                    params![credential, accept, url],
                )?;
            }
            for r in &changes.stored {
                tx.execute(
                    "INSERT INTO http_responses (credential, accept, url, etag, last_modified, \
                     body, body_sha256, stored_at, last_used_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8) \
                     ON CONFLICT (credential, accept, url) DO UPDATE SET \
                     etag = excluded.etag, last_modified = excluded.last_modified, \
                     body = excluded.body, body_sha256 = excluded.body_sha256, \
                     stored_at = excluded.stored_at, last_used_at = excluded.last_used_at",
                    params![
                        credential,
                        accept,
                        r.url,
                        r.etag,
                        r.last_modified,
                        r.body,
                        r.body_sha256,
                        at
                    ],
                )?;
            }
            for url in &changes.reused {
                tx.execute(
                    "UPDATE http_responses SET last_used_at = ?4 \
                     WHERE credential = ?1 AND accept = ?2 AND url = ?3",
                    params![credential, accept, url, at],
                )?;
            }
            let max_age = i64::try_from(HTTP_RESPONSE_MAX_AGE.as_secs()).unwrap_or(i64::MAX);
            tx.execute(
                "DELETE FROM http_responses WHERE last_used_at < ?1",
                params![at.saturating_sub(max_age)],
            )?;
            tx.execute(
                "DELETE FROM http_responses WHERE rowid IN (SELECT rowid FROM (\
                 SELECT rowid, sum(length(body)) OVER (ORDER BY last_used_at DESC, rowid DESC) \
                 AS total FROM http_responses) WHERE total > ?1)",
                params![HTTP_RESPONSE_MAX_BYTES],
            )?;
            tx.commit()?;
            Ok(())
        })()
        .map_err(classify)
    }
}
